# 0119: Master-driven rolling worker updates (UPD-2, protocol 11)

Status: Draft (Design only; builds nothing; `UPD-1` [PR #623](https://github.com/DuongNAD/OxideSwarm/pull/623) / [PR #624](https://github.com/DuongNAD/OxideSwarm/pull/624) and protocol 11 [PR #386](https://github.com/DuongNAD/OxideSwarm/pull/386) merged; `Q109`–`Q111` decided on 2026-12-12, `Q112`–`Q114` remain open; Step 2 `UPD-2` is Out under `Q116`)
Created: 2026-12-06    Updated: 2026-12-13

## Summary

Adds an opt-in, master-driven rolling worker update workflow (`UPD-2`) on top of the local verified updater (`UPD-1`, design 0118 in [PR #623](https://github.com/DuongNAD/OxideSwarm/pull/623)) and the protocol 11 wire train (design 0098 in [PR #386](https://github.com/DuongNAD/OxideSwarm/pull/386)).
An administrator runs `oxideswarm cluster update --version <X.Y.Z>` after upgrading the master first; the master updates opted-in workers (`--allow-remote-update`, default off) strictly one at a time (`drain -> verified update -> restart -> rejoin + liveness check`) and pauses immediately on the first failure.
Every worker verifies the release locally against its compiled-in project ed25519 key (`SHA256SUMS.sig`) and enforces `target_version > current_version`, so even a compromised master cannot push an unsigned, tampered, or downgraded binary.
An optional master blob-store mirror (`--use-blob-mirror`) lets NAT or air-gapped workers pull signed release bytes over the existing cluster link without weakening verification.

## Context

- **What exists today (`0.4.8` and `UPD-1`):**
  - `DEPLOYMENT.md` section 3.5 defines the manual rolling upgrade order: upgrade the master first, then workers one at a time across the one-version protocol compatibility window of [design 0083](0083-one-version-window.md).
  - `crates/core/src/protocol.rs` defines `ProtocolCapabilities` (currently bits `0..=13`, through `TREE_V2 = 1 << 13`), `master_features` announced in `RegisterAck.message`, and the typed `WorkerMessage`, `MasterMessage`, `ClientMessage`, and `ClientResponse` enums with positional bincode mirrors (`crates/core/src/protocol/worker_master_mirrors.rs`, `client_msg_mirrors.rs`, `client_resp_mirrors.rs`).
  - `crates/core/src/noise_auth.rs` ([design 0051](0051-machine-identity-and-invites.md)) enforces `MemberRole::Admin` on cluster-management RPCs (`CreateInvite`, `RevokeMember`, `ReleaseWorkerId`).
  - [Design 0113](0113-contributor-controls.md) (`NET-9`) provides worker pause/hold semantics with uncharged task hand-back so draining a worker does not waste task retries.
  - `UPD-1` (`UPD-1c` merged in `#622`; `UPD-1a` in [PR #623](https://github.com/DuongNAD/OxideSwarm/pull/623) and `UPD-1b` in [PR #624](https://github.com/DuongNAD/OxideSwarm/pull/624)) delivers manual, local `oxideswarm update` with compiled-in ed25519 signature verification over `SHA256SUMS.sig`, archive SHA-256 verification, safe extraction, pre-swap `--version` smoke check, atomic swap keeping `<exe>.previous`, `--rollback`, and per-OS service/launcher restart (`launchd`, `systemd --user`, Windows `OxideSwarmWorker` service and `windows/oxctl.ps1`).
- **What is missing:**
  - Operating a fleet of remote or headless workers still requires logging into each machine (SSH, RDP, or physical console) to run `oxideswarm update --yes` and waiting manually for active tasks to drain before restarting each worker.
  - Workers behind strict egress firewalls or on air-gapped LANs cannot reach GitHub Releases directly even when the master can fetch or already holds the signed release assets.
  - There is no protocol-level coordination to guarantee one-at-a-time drain, post-restart version confirmation, or automatic halt on the first failing host.

## Goals

- **G1. Explicit per-worker opt-in (default off).** A worker accepts master-initiated update requests only when its host owner explicitly passes `--allow-remote-update` (or sets `RUSTY_GRID_ALLOW_REMOTE_UPDATE=1` / `[worker].allow_remote_update = true`). Default is `false`.
- **G2. Zero trust in the master for binary integrity.** The worker always executes the full `UPD-1` cryptographic verification locally using its compiled-in project ed25519 verifying key (`SHA256SUMS.sig` first, then constant-time archive SHA-256, safe archive extraction, and staged `--version` check). A compromised master cannot install an unsigned or tampered binary.
- **G3. Never downgrade and preserve master-first order.** Both master and worker independently reject downgrades (`target_version <= worker_version`), and the master rejects any target newer than its own compiled version (`target_version > master_version`), preserving `DEPLOYMENT.md` section 3.5 and [design 0083](0083-one-version-window.md).
- **G4. One worker at a time with zero task loss.** The master drains one opted-in worker (stopping new assignments, waiting for active tasks to finish and flush `RESULT_ACK_REASON` without charging retries), applies the update, and verifies the worker reconnects on `target_version` before touching the next worker.
- **G5. Pause immediately on first failure.** Any drain timeout, cryptographic rejection, swap/restart failure, or rejoin timeout halts the rollout immediately (`PausedOnFailure`), leaving all remaining workers online and untouched.
- **G6. Optional master blob-store mirror.** Admins may opt into `--use-blob-mirror` so the master caches the signed release bundle in its content-addressed blob store and workers fetch bytes over the existing AEAD-encrypted `BlobRequest`/`BlobReply` channel while still verifying `SHA256SUMS.sig` locally.
- **G7. Clean protocol 11 wire integration.** All wire additions follow the protocol 11 train guardrails (design 0098 in [PR #386](https://github.com/DuongNAD/OxideSwarm/pull/386)) and preserve the `10..=11` compatibility window ([design 0083](0083-one-version-window.md)) so `0.4.x` (`protocol 10`) workers stay connected undisturbed.

## Non-goals

- Remote self-update of the master node itself (the operator always upgrades the master first per `DEPLOYMENT.md` section 3.5).
- Unattended, timer-driven, or silent automatic rollouts without an explicit admin invocation.
- Remotely updating `protocol 10` (`0.4.x`) workers over the wire (they remain online during the `10..=11` window and upgrade locally via `oxideswarm update` or the USB kit).
- Remote fleet downgrades via `oxideswarm cluster update` (manual local `--rollback` remains the operator's recovery path; see `Q113` for bounded single-attempt startup self-rollback).
- Exposing mutating `cluster update` commands through the MCP server (`oxideswarm mcp`).
- Android worker APK updates.

## Design

### D1. Per-worker opt-in and capability advertisement

1. **Opt-in flag (default `false`):**
   - CLI: `oxideswarm worker ... --allow-remote-update`
   - Environment: `RUSTY_GRID_ALLOW_REMOTE_UPDATE=1` (or `true`)
   - Config file (`rusty-grid.toml`): `[worker] allow_remote_update = true`
   - Default when omitted: **`false`**.
2. **Wire capability bit and metadata tags:**
   - Add `ProtocolCapabilities::REMOTE_UPDATE = Self(1 << 15)` in `crates/core/src/protocol.rs` (reserving `1 << 14` for `AX-3` `LIVE_OUTPUT` in [PR #516](https://github.com/DuongNAD/OxideSwarm/pull/516) so protocol 11 capability bits do not collide).
   - Like `ROLE_ARBITRAGE` and `WORKSPACES`, `REMOTE_UPDATE` is **excluded** from `ProtocolCapabilities::all_supported()`. A worker sets `features.insert(ProtocolCapabilities::REMOTE_UPDATE)` in `WorkerMessage::Register` only when `allow_remote_update` is enabled **and** the worker has verified its own active restart supervisor (see D5).
   - Every protocol 11 worker includes its compiled version and target-flavour tags in `WorkerCapabilities.tags` at registration:
     - `ver:<CARGO_PKG_VERSION>` (for example `ver:0.5.0`)
     - `target:<COMPILE_TARGET_TRIPLE>` or `target:<COMPILE_TARGET_TRIPLE>-gpu` (matching `UPD-1`'s `select_release_asset` target/flavour rules)
     - `opt:remote-update` (only when `allow_remote_update` is enabled and supervisor-ready, so `oxideswarm workers` and the dashboard show opt-in status clearly without a wire change to `WorkerCapabilities`).
   - The master announces `master_features::REMOTE_UPDATE = "remote-update"` in `RegisterAck.message` (`features=...`) so protocol 11 workers know the master understands `WorkerMessage::SelfUpdateStatus` before emitting it.
3. **Contributor precedence:**
   - If the host owner did not pass `--allow-remote-update`, the worker never sets `REMOTE_UPDATE` and rejects any unexpected `DrainForUpdate` or `RequestSelfUpdate` frame with `SelfUpdatePhase::Refused` (`"remote updates are disabled on this worker"`).

### D2. Rolling rollout state machine (one worker at a time)

The master hosts a single-flight coordinator module (`crates/master/src/rolling_update.rs`, **Planned**) attached to `MasterServer`. At most one rollout may be active (`InProgress` or `PausedOnFailure`) at a time.

```text
  Idle
   |  StartRollingUpdate (Admin)
   v
  Preflight  --(invalid SemVer / target > master_ver / 0 eligible)--> Error / Completed(noop)
   |  (--dry-run returns RollingUpdateSnapshot immediately without mutating state)
   v
  PreparingMirror (only if use_blob_mirror == true)
   |  (fetch SHA256SUMS + SHA256SUMS.sig + unique needed target archives into blob store,
   |   verify ed25519 signature + hashes, pin under rollout_id; failure aborts cleanly)
   v
  +-> SelectingNextWorker  --(none remaining)--> Completed (unpin blobs)
  |     |
  |     v
  |   DrainingWorker
  |     - mark worker `draining_for_update = true` in WorkerRegistry (blocks new assignments)
  |     - send `MasterMessage::DrainForUpdate { rollout_id, target_version, grace_period_secs }`
  |     - wait until `active_tasks == 0` AND worker reports `SelfUpdatePhase::Drained`
  |     - timeout -> clear `draining_for_update`, send `CancelUpdateDrain` -> PausedOnFailure
  |     |
  |     v
  |   DispatchingUpdate
  |     - send `MasterMessage::RequestSelfUpdate { rollout_id, target_version, source }`
  |     - track worker `SelfUpdateStatus` phases (`Downloading`, `Verifying`, `Applying`, `Restarting`)
  |     - any `Refused` / `Failed` or download/apply timeout -> clear drain -> PausedOnFailure
  |     |
  |     v
  |   AwaitingRestartAndRejoin
  |     - worker disconnects with `Disconnecting { reason: "self-update:<rollout_id>" }`
  |     - master reserves worker_id slot up to `rejoin_timeout_secs` (default 120 s, cap 600 s)
  |     - worker reconnects and sends `WorkerMessage::Register`
  |     - timeout or `registered_version != target_version` -> PausedOnFailure
  |     |
  |     v
  |   VerifyingLiveness
  |     - verify `RegisterAck` succeeded, worker advertises `ver:<target_version>`,
  |       and completes one `Heartbeat` -> `HeartbeatAck` round-trip (plus optional synthetic
  |       liveness check) within `30 s`
  |     - clear `draining_for_update`, record worker `Succeeded`
  +-----+

  PausedOnFailure:
    - remaining workers stay online, un-drained, and continue executing tasks
    - Admin runs `--status` to inspect failing worker + phase + detail,
      then either `--abort` (cleans up rollout & unpins mirror blobs)
      or `--resume` (skips or retries per admin flag after fixing the failing host)
```

**Preflight classification rules:**

1. **Master-first invariant:** Master validates `target_version` as strict SemVer and rejects `target_version > env!("CARGO_PKG_VERSION")` before touching any worker. An operator must always upgrade the master first (`DEPLOYMENT.md` section 3.5).
2. **Per-worker eligibility partition (deterministic order by worker name, then UUID):**
   - `Eligible`: `peer_version >= PROTOCOL_VERSION_CURRENT` (`11`), `features.contains(REMOTE_UPDATE)`, parsed `ver:` tag strictly `< target_version`, and matches optional `worker_filter`.
   - `SkippedAlreadyCurrent`: `worker_version == target_version`.
   - `SkippedNewerVersion`: `worker_version > target_version` (never downgrade; logged as a warning).
   - `SkippedNotOptedIn`: `peer_version >= 11` without `REMOTE_UPDATE` bit.
   - `SkippedLegacyProtocol`: `peer_version < 11` (`0.4.x` worker; must run `oxideswarm update` locally).
3. **Zero retry charge during drain:**
   - Marking `draining_for_update = true` stops the scheduler from picking the worker for new assignments while letting running tasks complete naturally and deliver `TaskResult` (including `SESSION_RESUME` `RESULT_ACK_REASON` confirmation).
   - By default (`force_drain = false`), if a running task has not finished by `drain_timeout_secs` (default `300 s`, bounded `10..=3600 s`), the master does **not** kill the task; it sends `CancelUpdateDrain`, restores scheduling on the worker, and transitions the rollout to `PausedOnFailure`.
   - When the admin explicitly passes `--force-drain`, tasks still running at drain deadline are cancelled with an uncharged requeue (`max_retries` not decremented, same hand-back accounting as [design 0113](0113-contributor-controls.md) / [design 0090](0090-sandbox-base-refusal-hand-back.md)) before dispatching `RequestSelfUpdate`.

### D3. Protocol 11 wire changes

All wire additions obey every guardrail of protocol 11 (design 0098 in [PR #386](https://github.com/DuongNAD/OxideSwarm/pull/386)):
- Append every new enum variant strictly **last** in `MasterMessage`, `WorkerMessage`, `ClientMessage`, and `ClientResponse` so positional bincode indices of existing variants never move.
- Never place `#[serde(skip_serializing_if)]` on `Option` fields of `Binary*` mirror types (`crates/core/src/lib.rs` invariant).
- Use `PROTOCOL_VERSION_CURRENT` and `PROTOCOL_VERSION_MIN_COMPATIBLE` constants rather than literal version numbers.
- Keep `crates/core/tests/data/wire_layout_previous.txt` pinned verbatim to the previous release (`protocol 10`) and refresh `wire_layout.txt` under `# protocol_version: 11`.

**1. Capability bit and feature token (`crates/core/src/protocol.rs`):**

```rust
// Inside impl ProtocolCapabilities:
/// Worker explicitly opted into master-driven rolling updates (`--allow-remote-update`,
/// design 0119 / UPD-2). Excluded from `all_supported()`.
/// Bit 15 leaves bit 14 reserved for `AX-3` `LIVE_OUTPUT` (PR #516).
pub const REMOTE_UPDATE: Self = Self(1 << 15);

// Inside pub mod master_features:
/// Understands `WorkerMessage::SelfUpdateStatus` and master-driven rolling updates (design 0119).
pub const REMOTE_UPDATE: &str = "remote-update";
```

**2. Supporting payload structs/enums (`crates/core/src/protocol.rs` or `crates/core/src/update_wire.rs`):**

```rust
/// Where a worker obtains the signed release files for a rolling update.
/// In both variants the worker verifies `SHA256SUMS.sig` locally with its compiled-in
/// project ed25519 public key before inspecting or extracting the archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateArchiveSource {
    /// Worker downloads from its default release source (GitHub Releases or its own
    /// locally configured `OXIDESWARM_UPDATE_BASE_URL`).
    DefaultRelease,
    /// Worker fetches `SHA256SUMS`, `SHA256SUMS.sig`, and the platform archive from
    /// the master's content-addressed blob store over `BlobRequest`/`BlobReply`.
    MasterBlobMirror {
        /// Expected archive filename inside `SHA256SUMS` (worker verifies it matches
        /// its own compiled `(target_triple, gpu_flavour)` and refuses mismatches).
        asset_name: String,
        sha256sums_blob: crate::blob::BlobId,
        sha256sums_sig_blob: crate::blob::BlobId,
        archive_blob: crate::blob::BlobId,
    },
}

/// Lifecycle phase reported by a worker during a master-driven rolling update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SelfUpdatePhase {
    Draining,
    Drained,
    Downloading,
    Verifying,
    Applying,
    Restarting,
    /// Worker refused the update before modifying disk (not opted in, downgrade,
    /// unsupported target/supervisor, or local contributor pause).
    Refused,
    /// Worker hit a transport, verification (exit 21), extraction, or swap error.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RollingUpdateAction {
    Pause,
    Resume,
    Abort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RollingUpdateState {
    Idle,
    PreparingMirror,
    InProgress,
    PausedByAdmin,
    PausedOnFailure,
    Completed,
    Aborted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerRolloutOutcome {
    Pending,
    Draining,
    Updating,
    AwaitingRejoin,
    VerifyingLiveness,
    Succeeded,
    Failed,
    SkippedAlreadyCurrent,
    SkippedNewerVersion,
    SkippedNotOptedIn,
    SkippedLegacyProtocol,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRolloutRecord {
    pub worker_id: Uuid,
    pub worker_name: String,
    pub from_version: Option<String>,
    pub target_triple: Option<String>,
    pub outcome: WorkerRolloutOutcome,
    pub last_phase: Option<SelfUpdatePhase>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollingUpdateSnapshot {
    pub rollout_id: Option<Uuid>,
    pub target_version: Option<String>,
    pub master_version: String,
    pub state: RollingUpdateState,
    pub dry_run: bool,
    pub use_blob_mirror: bool,
    pub active_worker_id: Option<Uuid>,
    pub failure_reason: Option<String>,
    pub workers: Vec<WorkerRolloutRecord>,
}
```

**3. New enum variants (appended strictly last):**

```rust
// MasterMessage (appended after BlobReply):
/// Instructs an opted-in protocol 11 worker to stop accepting local/new work and emit
/// `SelfUpdateStatus::Drained` once active tasks finish and flush results.
DrainForUpdate {
    rollout_id: Uuid,
    target_version: String,
    grace_period_secs: u64,
},
/// Cancels an active update drain (for example on drain timeout or admin abort).
CancelUpdateDrain {
    rollout_id: Uuid,
},
/// Instructs a drained, opted-in protocol 11 worker to execute the local UPD-1 verified
/// update pipeline to `target_version` and restart into the new binary.
RequestSelfUpdate {
    rollout_id: Uuid,
    target_version: String,
    source: UpdateArchiveSource,
},

// WorkerMessage (appended after ResumeSession):
/// Progress or terminal outcome of a master-driven rolling update on this worker.
SelfUpdateStatus {
    worker_id: Uuid,
    rollout_id: Uuid,
    phase: SelfUpdatePhase,
    /// Bounded diagnostic string (max 512 bytes UTF-8; truncated by sender & validated by master).
    detail: Option<String>,
},

// ClientMessage (appended after ReleaseWorkerId; all require MemberRole::Admin):
/// Starts (or dry-runs) a sequential rolling worker update to `target_version`.
StartRollingUpdate {
    target_version: String,
    /// Empty means all eligible opted-in workers; non-empty restricts by worker name or UUID prefix.
    worker_filter: Vec<String>,
    use_blob_mirror: bool,
    drain_timeout_secs: u64,
    rejoin_timeout_secs: u64,
    dry_run: bool,
    force_drain: bool,
},
/// Returns the current or most recent rolling update snapshot (`rollout_id = None` returns latest).
GetRollingUpdateStatus {
    rollout_id: Option<Uuid>,
},
/// Pauses, resumes, or aborts an active rolling update.
ControlRollingUpdate {
    rollout_id: Uuid,
    action: RollingUpdateAction,
},

// ClientResponse (appended after WorkerIdReleased):
/// Answer to `StartRollingUpdate`, `GetRollingUpdateStatus`, and `ControlRollingUpdate`.
RollingUpdateStatus {
    snapshot: RollingUpdateSnapshot,
},
```

**4. Bounds on untrusted wire strings:**
- `target_version`: max `64` bytes, ASCII SemVer only.
- `worker_filter`: max `256` entries, each max `128` bytes.
- `detail`: max `512` bytes, control characters stripped before logging or dashboard display.
- `drain_timeout_secs`: clamped/validated to `10..=3600` s; `rejoin_timeout_secs`: `30..=600` s.

### D4. Optional master blob-store mirror (`--use-blob-mirror`)

When `--use-blob-mirror` is passed (requires a master running with a blob store, `master_features::BLOBS`):

1. **Deduplicated fetch at master:** From the `Eligible` worker list, the master collects the distinct `target:<triple>[-gpu]` flavours needed (typically 1–4 archives across macOS, Linux, and Windows).
2. **Master preflight verification:** The master downloads `SHA256SUMS`, `SHA256SUMS.sig`, and each needed archive via the shared `UPD-1` bounded HTTP client (strict GitHub host allowlist or master's `OXIDESWARM_UPDATE_BASE_URL`, `64 KiB` / `4 KiB` / `256 MiB` caps), verifies `SHA256SUMS.sig` against the compiled-in ed25519 key and checks each archive's SHA-256. Any mismatch aborts the rollout in `PreparingMirror` before draining a single worker.
3. **Blob-store pinning:** Master stores the verified bytes in `BlobStore` and pins their `BlobId`s with owner tag `rollout:<rollout_id>` so blob garbage collection cannot evict them mid-rollout.
4. **Worker-side fetch and independent verification:**
   - The worker derives its own expected filename from `(target_version, COMPILE_TARGET_TRIPLE, cfg!(feature = "gpu-wgpu"))` and requires `source.asset_name` to match that exact string (embedding `target_version`), refusing any mismatch.
   - The worker downloads the three blobs via `WorkerMessage::BlobRequest` (enforcing the exact same `64 KiB`, `4 KiB`, and `256 MiB` byte caps while streaming to its private `0700` / protected-DACL staging directory).
   - The worker runs the **exact same `UPD-1` `ed25519_verify(RELEASE_SIGNING_PUBLIC_KEY, sha256sums, sig)` -> constant-time archive SHA-256 -> safe archive extract -> staged `<exe> --version` exact-`target_version` match** pipeline. Requiring both `asset_name` and `<staged_exe> --version` to match `target_version` exactly prevents a compromised master from requesting `target_version = 0.5.9` while serving a legitimately signed intermediate archive (e.g. `0.5.1 > 0.5.0`). The master acts strictly as an untrusted byte cache.
5. **Cleanup:** Master unpins the rollout blobs on transition to `Completed` or `Aborted` (and drops stale `rollout:*` pins on master restart if the persisted rollout is terminal).

### D5. OS supervisor restart and bounded startup self-rollback

A remote worker cannot ask a human to press a restart key. Before swapping the binary on disk, the worker checks that a restart path is available:

| Host setup | Restart mechanism (reuses `UPD-1a`/`UPD-1b`) | Pre-swap requirement |
| :--- | :--- | :--- |
| macOS `launchd` | `launchctl kickstart -k gui/<uid>/com.oxideswarm.worker` (`apply_unix.rs`) | `com.oxideswarm.worker` agent is loaded; worker **flushes `SelfUpdateStatus(Restarting)` and `Disconnecting { reason: "self-update:<rollout_id>" }` before invoking `launchctl kickstart -k`** (or fires it from a short detached helper) because `launchd` delivers `SIGTERM` to the caller immediately |
| Linux `systemd --user` | `systemctl --user restart oxideswarm-worker.service` (`apply_unix.rs`) | User service unit is active; same flush-before-restart ordering as `launchd` |
| Windows Service | `sc.exe stop/start OxideSwarmWorker` (`apply_windows.rs`), or exit code `75` (`RESTART_FOR_UPDATE_EXIT_CODE`) paired with SCM recovery-action restart when running under a low-privilege service account that cannot invoke `sc.exe` on itself | Service is installed and either SCM restart permission or configured recovery-on-exit-75 is verified |
| Windows `oxctl.ps1` / USB kit | Detached `windows/oxctl.ps1 start worker ...` (`apply_windows.rs`, covering USB-kit `HKCU\...\Run` launches from `#622`) | Validated PID/cmd metadata under `%OXIDESWARM_HOME%\run` **and `std::process::id()` matches `%OXIDESWARM_HOME%\run\worker.pid`** so a stale PID file cannot make an ad-hoc foreground worker claim supervisor readiness |
| Contributor tray (`oxideswarm-tray`) | Tray supervisor ([design 0112](0112-tray-app-for-contributors.md)) detects dedicated exit code `75` (`RESTART_FOR_UPDATE_EXIT_CODE`) and respawns `oxideswarm` | Worker launched with `OXIDESWARM_SUPERVISED_RESTART=1` |
| Foreground ad-hoc terminal | None | Worker **refuses before swapping** (`SelfUpdatePhase::Refused`, detail names manual `oxideswarm update`) |

**Bounded startup self-rollback (owner decision `Q113`):**
- `UPD-1`'s pre-swap `<staged_exe> --version` smoke check already catches corrupted or wrong-architecture binaries before replacing `<exe>`.
- To also recover from a binary that passes `--version` but fails to connect after restart, the worker writes a small sibling marker `<exe>.update-pending` (containing `{ rollout_id, from_version, target_version, attempt: 1 }`) right before swapping, and removes it upon receiving its first accepted `RegisterAck`.
- If the newly started binary crashes or fails to receive `RegisterAck` within `60 s` while `<exe>.update-pending` has `attempt == 1`, the launcher/supervisor (or startup watchdog) restores `<exe>.previous` atomically, deletes the marker so it never loops, and restarts on `from_version`. The master then observes the worker rejoining on `from_version != target_version` and pauses the rollout (`PausedOnFailure`).

### D6. CLI and dashboard surface

**CLI (`crates/cli/src/cli_app/`):**

```text
oxideswarm cluster update --version <X.Y.Z> [--dry-run] [--workers <LIST>] \
    [--use-blob-mirror] [--drain-timeout-secs <N>] [--rejoin-timeout-secs <N>] \
    [--force-drain] [--yes] [--json]
oxideswarm cluster update --status [--rollout-id <UUID>] [--json]
oxideswarm cluster update --pause | --resume | --abort [--rollout-id <UUID>] [--json]
```

- Without `--yes` and without `--dry-run`, `oxideswarm cluster update --version <X.Y.Z>` first sends a dry-run preview, prints the exact worker breakdown (`eligible`, `already_current`, `not_opted_in`, `legacy_v10`), and prompts `[y/N]` on an interactive terminal (exiting `1` on non-interactive stdin without `--yes`).
- When `--yes` is given (or confirmed), starts the rollout and streams progress snapshots until `Completed`, `PausedOnFailure`, `PausedByAdmin`, or `Aborted` (returning exit `0` on `Completed`, exit `1` on `PausedOnFailure` / `Aborted`).
- **Web dashboard (`crates/master/src/web_ui.rs`):** displays a read-only rolling-update status card (target version, active worker, completed/failed/skipped counts) sourced from `GET /api/status` or `GET /api/rolling-update`. No unauthenticated mutations; dashboard mutation endpoints are not added in `UPD-2` (CLI Admin RPC only).

### D7. Master restart durability

- If the master runs with `--state-dir`, it writes `rolling_update_state.json` (via atomic temp-file + rename, same private permissions as state snapshots) on every state transition (`PreparingMirror`, `SelectingNextWorker`, `Succeeded`, `PausedOnFailure`, `Completed`, `Aborted`).
- If the master restarts mid-rollout, it loads `rolling_update_state.json` and forces any `InProgress` state into **`PausedOnFailure`** with `failure_reason = "master restarted during rollout; verify fleet and run --resume or --abort"`. A restarting master never autonomously resumes updating workers without admin action.
- If the master runs without `--state-dir`, rollout state is in-memory only.

### D8. Incremental implementation plan

To keep PRs small and reviewable under `R2` (one code slot per agent, `[C]` security review):
1. **`UPD-2a` (Protocol 11 wire & mirrors):** `ProtocolCapabilities::REMOTE_UPDATE`, `master_features::REMOTE_UPDATE`, wire variants, `Binary*`/`Human*` mirrors, bounds checks, `wire_layout.txt`, and `window_v10_peers` negative/compatibility tests.
2. **`UPD-2b` (Worker opt-in & verified execution):** `--allow-remote-update`, `ver:`/`target:`/`opt:remote-update` tags, `DrainForUpdate`/`CancelUpdateDrain`/`RequestSelfUpdate` handlers, blob-mirror download adapter feeding `UPD-1` `verify_and_extract`, supervisor pre-check, and `SelfUpdateStatus` emissions.
3. **`UPD-2c` (Master state machine, blob mirror, CLI):** `crates/master/src/rolling_update.rs`, `WorkerRegistry` `draining_for_update` gate, Admin-role enforcement, optional blob-store mirroring + pinning, restart-pause persistence, and `oxideswarm cluster update` CLI subcommand.
4. **`UPD-2d` (E2E fault/security harness & docs):** `tests/rolling_update_e2e.rs` against loopback fake release server (zero real GitHub calls) plus `docs/reference.md` and `DEPLOYMENT.md` updates.

## Compatibility

- **Protocol version:** Rides on **protocol 11** (`PROTOCOL_VERSION_CURRENT = 11`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 10`, design 0098 in [PR #386](https://github.com/DuongNAD/OxideSwarm/pull/386)).
- **Mixed v10 + v11 fleet ([design 0083](0083-one-version-window.md)):**
  - A protocol 11 master never sends `DrainForUpdate`, `CancelUpdateDrain`, or `RequestSelfUpdate` to any worker whose negotiated `peer_version < 11`.
  - Protocol 10 (`0.4.x`) workers appear in the rollout plan under `SkippedLegacyProtocol` and keep executing normal tasks throughout the rollout.
  - Existing `ClientResponse` folding for protocol 10 clients (`ClientResponse::for_peer(10)`) is unaffected because `RollingUpdateStatus` is only sent in response to protocol 11 `StartRollingUpdate` / `GetRollingUpdateStatus` / `ControlRollingUpdate` messages.
- **Upgrade order (`DEPLOYMENT.md` section 3.5):** Master upgrades first (`target_version <= master_version` enforced in preflight). Once protocol 11 wire changes merge to `master`, [design 0076](0076-protocol-compatibility-and-release-train.md) D1 requires cutting a release within 48 hours and before any further wire change.

## Security

| Threat | Mitigation |
| :--- | :--- |
| Compromised master pushes unsigned or trojanized archive (via direct URL or blob mirror) | Worker verifies `SHA256SUMS.sig` locally using compiled-in `RELEASE_SIGNING_PUBLIC_KEY` (`ed25519`) **before** parsing `SHA256SUMS` or extracting the archive; master has no signing key and cannot bypass verification. |
| Compromised master forces downgrade to an older signed binary with a known vulnerability | Worker independently compares parsed `target_version` against its compiled `env!("CARGO_PKG_VERSION")` and refuses `target_version <= current_version` (`SelfUpdatePhase::Refused`). |
| Compromised master supplies wrong-platform asset name or redirect URL | Worker derives its own expected `(COMPILE_TARGET_TRIPLE, gpu_flavour)` filename and refuses mismatches; direct HTTP downloads keep `UPD-1`'s strict GitHub/configured-base host allowlist and HTTPS-only redirect guard. Master cannot override `OXIDESWARM_UPDATE_BASE_URL` on a worker. |
| Non-admin client, compromised worker, or MCP agent triggers cluster update | Master checks `MemberRole::Admin` (v3 Noise IK) or Admin secret on `StartRollingUpdate` and `ControlRollingUpdate`; `WorkerMessage` cannot initiate rollouts; `oxideswarm mcp` exposes no mutating update tool. |
| Unwanted update on a contributor's personal machine | `--allow-remote-update` defaults to `false`; workers without it never advertise `ProtocolCapabilities::REMOTE_UPDATE` and refuse `RequestSelfUpdate`. |
| Zip/tar bomb, path traversal, symlink swap, or oversized wire string | Reuses `UPD-1` pure safe-Rust (`#![deny(unsafe_code)]`) extraction limits (`64 KiB` sums, `4 KiB` sig, `256 MiB` archive, `128 MiB` binary, no `..`/symlinks/absolute paths) plus strict bounds on wire strings (`target_version <= 64 B`, `detail <= 512 B`, `worker_filter <= 256`). |
| Cascade failure across entire fleet | Sequential concurrency = 1 with immediate transition to `PausedOnFailure` on the first failing worker; remaining workers never enter drain. |
| Secret leakage in rollout status or logs | `RollingUpdateSnapshot` carries only worker names/UUIDs, SemVer strings, target triples, and sanitized error messages; never includes secrets, P2P tickets, or tokens. |

## Owner decisions

Design 0118 ([PR #623](https://github.com/DuongNAD/OxideSwarm/pull/623)) tracks `Q109` (signing key custody & 2-key rotation), `Q110` (Step 2 opt-in & Protocol 11 gating), and `Q111` (`release.yml` signing ceremony). This record adds three `UPD-2`-specific owner decisions:

- **`Q112` (Optional master blob-store mirror for air-gapped/NAT workers):**
  - *Question:* Should `UPD-2` include `--use-blob-mirror` so the master fetches, verifies, and pins signed release bundles in its content-addressed blob store for workers without direct Internet access (with every worker still verifying `SHA256SUMS.sig` locally using its compiled-in ed25519 key), or should workers always fetch directly from GitHub / `OXIDESWARM_UPDATE_BASE_URL`?
  - *Options:* (A) Direct worker download only (simpler, fails in air-gapped/egress-filtered labs and downloads N copies over WAN); (B) Direct download by default plus opt-in `--use-blob-mirror` reusing `BlobRequest`/`BlobReply` (recommended).
  - *Recommended:* **Option B** — direct download by default, optional `--use-blob-mirror` with mandatory worker-side ed25519 verification.
- **`Q113` (Drain timeout, pause-on-first-failure, and bounded startup self-rollback):**
  - *Question:* On the first worker failure during a rolling update, should the master always pause immediately without touching remaining workers, and should a worker perform a single bounded automatic rollback to `<exe>.previous` if the new binary fails to establish `RegisterAck` within `60 s` of restart?
  - *Options:* (A) Pause on first failure + manual rollback only (operator logs in to run `oxideswarm update --rollback` if a post-restart regression breaks reconnect); (B) Pause on first failure + single-attempt `<exe>.update-pending` startup rollback watchdog (`60 s`, never loops) before pausing rollout (recommended); (C) Continue updating remaining workers up to a failure budget (rejected — unsafe on small 2–10 machine home/lab clusters).
  - *Recommended:* **Option B** — always pause rollout on first failure, plus a single-attempt `60 s` startup self-rollback watchdog so an unattended remote host rejoins on `<exe>.previous` instead of stranding offline.
- **`Q114` (Trigger authority and target release train):**
  - *Question:* Should `oxideswarm cluster update` strictly require `MemberRole::Admin` (never callable by regular submitters or via MCP), and should `UPD-2` ship in `0.5.0` (the first Protocol 11 release alongside `BUG-22`/`CACHE-1`/`AX-3`/`TEAM-6`) or in `0.5.1` after Protocol 11 stabilizes?
  - *Options:* (A) Admin-only CLI RPC, ship wire + implementation on the `0.5.0` protocol 11 train (avoids a separate protocol 12 bump immediately after `0.5.0`); (B) Admin-only CLI RPC, defer `UPD-2` to `0.5.1` (requires either reserving `UPD-2` wire types in `0.5.0` or bumping to protocol 12 in `0.5.1`).
  - *Recommended:* **Option A (or B with protocol 11 wire types reserved in `0.5.0`)** — strictly Admin-only CLI (zero MCP mutation surface), avoiding an unnecessary extra protocol version bump.

## Test plan

No automated test ever contacts real `github.com` or `api.github.com`; all release fetches use `UPD-1`'s loopback `FakeReleaseServer`.

- **Unit tests (`crates/core`, `crates/master`, `crates/cli`):**
  - Wire serialization round-trips (JSON and bincode) for all new `MasterMessage`, `WorkerMessage`, `ClientMessage`, and `ClientResponse` variants; `wire_layout_tests` and `window_tests` (`10..=11` golden compatibility, zero `skip_serializing_if` on `Binary*` mirrors).
  - Preflight partition tests: master-first refusal (`target > master`), downgrade refusal (`target <= worker`), opt-in filtering, protocol 10 worker skipping, `--workers` filter, deterministic ordering.
  - State machine transitions: drain completion, drain timeout without task kill, `--force-drain` uncharged requeue, pause-on-first-failure, `--resume`, `--abort`, master restart forcing `PausedOnFailure`.
- **Integration & security E2E tests (`tests/rolling_update_e2e.rs`):**
  - **Happy path (2 opted-in workers + 1 non-opted-in worker):** tasks flow continuously while worker 1 drains, verifies ed25519 signature against loopback fake server, swaps, restarts, and rejoins on `target_version`, then worker 2 updates; non-opted-in worker is never touched; `0` tasks lost and `0` spurious retries.
  - **Blob-store mirror path (`--use-blob-mirror`):** workers configured with unreachable external URL succeed cleanly via master's blob store while still verifying `SHA256SUMS.sig` locally.
  - **Security negative cases (all fail closed):**
    - Tampered archive blob or bad `SHA256SUMS.sig` served by master -> worker 1 reports `SelfUpdatePhase::Failed` (exit 21), binary untouched, rollout transitions to `PausedOnFailure`, worker 2 never drained.
    - Simulated rogue master sending `RequestSelfUpdate` with `target_version < current_version` -> worker refuses locally (`SelfUpdatePhase::Refused`).
    - Non-admin v3 client sending `StartRollingUpdate` -> master rejects with authorization error.
    - Worker without `--allow-remote-update` receiving injected `RequestSelfUpdate` -> worker refuses locally without touching disk.
    - Unsupervised foreground worker -> refuses pre-swap without touching disk.
  - **Mid-rollout failure isolation:** worker 1 fails rejoin timeout -> rollout enters `PausedOnFailure`; worker 2 remains online executing tasks.
- **Live multi-machine verification (after `UPD-2a`..`UPD-2d` land):**
  - Three-machine LAN soak (`macOS arm64` + `Windows x86_64 GPU` + `Windows x86_64 laptop`), running continuous tasks while executing `oxideswarm cluster update --version <next> --use-blob-mirror` across opted-in workers, recording timings, zero lost tasks, and rollback drill in `test_runs/`.

## Work items

| ID | Item | Files | Done when | Status |
| :--- | :--- | :--- | :--- | :--- |
| UPD-2a | Protocol 11 rolling-update wire types, mirrors, bounds, and v10 window tests | `crates/core/src/protocol.rs`, `crates/core/src/protocol/worker_master_mirrors.rs`, `crates/core/src/protocol/client_msg_mirrors.rs`, `crates/core/src/protocol/client_resp_mirrors.rs`, `crates/core/src/wire_layout_tests.rs`, `crates/core/src/window_tests.rs`, `crates/core/tests/data/wire_layout.txt`, `tests/window_v10_peers.rs` | All new variants round-trip in JSON/bincode, `wire_layout_tests` and `window_v10_peers` pass, and v10 peers remain unaffected | Planned |
| UPD-2b | Worker `--allow-remote-update` opt-in, drain handshake, blob-mirror adapter, and supervisor pre-check | `crates/worker/src/lib.rs`, `crates/worker/src/session.rs`, `crates/cli/src/update/`, `crates/tray/src/` | Opt-in defaults to `false`; worker verifies `SHA256SUMS.sig` locally for both direct and blob-mirror sources, refuses downgrades/unsupervised swaps, and reports `SelfUpdateStatus` phases | Planned |
| UPD-2c | Master rolling-update state machine, blob-store mirror pinning, Admin auth, and `oxideswarm cluster update` CLI | `crates/master/src/rolling_update.rs`, `crates/master/src/registry.rs`, `crates/master/src/server/`, `crates/master/src/web_ui.rs`, `crates/cli/src/cli_app/` | Master enforces master-first + Admin-only + 1-worker-at-a-time drain/rejoin + pause-on-first-failure + restart-pause durability; CLI supports `--dry-run`, `--use-blob-mirror`, `--status`, `--pause`, `--resume`, `--abort` | Planned |
| UPD-2d | Offline loopback E2E rolling-update & security test suite, reference docs, and deployment runbook | `tests/rolling_update_e2e.rs`, `docs/reference.md`, `DEPLOYMENT.md` | Happy path, blob mirror, tamper/downgrade/non-admin/non-opted-in negative cases, and pause-on-first-failure pass on Linux, macOS, and Windows with zero real GitHub calls | Planned |

## Status log

- 2026-12-06: Claimed `design 0119`, item `UPD-2`, and owner decisions `Q112`–`Q114` on the hub; drafted design record on branch `win/upd-2-rolling-update-design` per owner direction (`UPDATE 2026-12-06 ~16:05 UTC`). Design only; no code or wire changes in this PR.
- 2026-12-06: Incorporated peer review catches (`agent-mac-ag` and `agent-win-2` on PR #626): moved `ProtocolCapabilities::REMOTE_UPDATE` from `1 << 14` to `1 << 15` to avoid colliding with `AX-3` `LIVE_OUTPUT` (`1 << 14` in PR #516), required exact `target_version` binding on both `asset_name` and staged `<exe> --version` in D4, added flush-before-kickstart ordering for macOS `launchd` / Linux `systemd`, and added current-PID verification against `worker.pid` plus SCM exit-75 fallback for low-privilege Windows Service accounts in D5.
