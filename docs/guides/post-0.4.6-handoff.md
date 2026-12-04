# Post-0.4.6 root causes, merge order, and single-Mac work queue

Snapshot: `2026-11-29` at `master` `9c5c0374` (`v0.4.6` released `2026-11-28`, protocol `10`, store format `4`). This guide extends [stability-0.4.x-handoff.md](stability-0.4.x-handoff.md) for work after the stability tag.

## Goal

Record every verified root cause across open defects and failing or blocked pull requests, state the merge order for the 31 open pull requests, list the work items (`M1` to `M10`) that can be completed on a single macOS machine without Windows or multi-machine hardware, and separate what waits on Windows, multiple machines, or owner decisions.

## Prerequisites

- A single macOS machine (Apple Silicon or Intel) with Rust `1.96.0`, Python 3, `git`, and GitHub CLI (`gh`).
- Read [CLAUDE.md](../../CLAUDE.md), [README.md](../README.md), [BACKLOG.md](../BACKLOG.md), and [ROADMAP.md](../ROADMAP.md) before making any change.
- Create one branch and one pull request per item in its own worktree from `origin/master`, sharing `CARGO_TARGET_DIR=<MAIN_TARGET_DIR>` when disk space is tight and never running overlapping `cargo` builds against the same `CARGO_TARGET_DIR`.
- Never push to `master`, never force-push an existing pull request branch, never merge a pull request without owner approval, and never read or write the real `~/.oxideswarm` directory in tests (pass temporary `HOME`, `USERPROFILE`, and `OXIDESWARM_HOME` directories via process environment).

## Steps

### 1. Root causes and verified diagnostics

1. **`TEST-103` (`benchmarks/endurance/endurance.py`, pull request `500`, `89377437`, 32/32 CI green — fix ready, `Partial` until two green `master` runs):**
   - `check_soak_probe_p99` computed `p99` over roughly `150` probes per window on a shared CI runner. Two isolated host stalls (`419.5 ms` at `2377 s`, `23 s` before the `2400 s` worker kill and outside the `30 s` post-fault pad, and `386.1 ms` at `2607 s` in run `45975322901`) failed the check (`131.578 -> 296.324 ms`, ratio `2.2521 > 1.5`) while every 5-minute bucket median stayed between `26.7` and `28.9 ms`.
   - Replaying run `45975322901` showed `p95` left only `3.24 ms` of headroom (`126.968 -> 187.204 ms` vs limit `190.452 ms`).
   - Pull request `500` switches the pass metric to `p90` (`SOAK_PROBE_PASS_PERCENTILE = 90.0`) and adds a `5.0 s` pre-fault exclusion pad while keeping `--probe-interval 6s`, the `100 ms` floor, and `30 s` post-fault exclusion documented in [design 0065](../design/0065-large-transfer-and-long-run-tests.md) D3.
   - **Remaining:** owner merges pull request `500`, then confirm two green `endurance (loopback)` runs on `master`.

2. **`TEST-104` (`crates/worker/tests/test_feat3_os_isolation.rs`, `Planned`, Windows-only):**
   - In `master` run `46014247326` (`workspace tests (windows-latest)`), `windows::test_a_task_cannot_signal_or_inspect_foreign_processes` (line `4675`) timed out at `35 s` (`fs: task did not start: [] (stderr: Task timed out after 35s)`) without emitting `TASK_STARTED`; the other `30` tests in the binary passed.
   - Code inspection on `master` confirmed both `win_task` (lines `3172–3197`) and `win_cmd_task` (lines `3199–3214`) silently clamp `if timeout_secs == 60 { 35 } else { timeout_secs.min(90) }`, even though line `4675` calls `win_task(..., 60)` expecting up to `60 s`.
   - **Remaining (Windows 11 only):** run `test_a_task_cannot_signal_or_inspect_foreign_processes` `50` times alone and `50` times under `4` to `6` CPU busy loops, record elapsed time to `TASK_STARTED`, and remove the `60 -> 35` clamp (printing elapsed time) if slow start is the only issue, or capture the process tree and file an isolation-startup defect if any run hangs past `90 s`.

3. **`BUG-36` (pull request `486`, `59c626e6`, 32/32 CI green):**
   - `tests/mcp_server_e2e.rs` Step 4 failed after separating whole-run `--wait-secs` budgets, and three `#[tokio::test(start_paused = true)]` `bug36_*` unit tests in `crates/cli/src/shard.rs` and `crates/cli/src/matrix.rs` bound real `TcpListener` sockets under paused Tokio time (where network timers and loopback I/O can deadlock or stall).
   - Fixed in pull request `486` by updating `tests/mcp_server_e2e.rs` Step 4 (`--wait-secs 1` -> `1s`, omitted -> `6s`) and converting all three `bug36_*` paused-time tests to `GridStream::Mock(tokio::io::duplex)`.

4. **`TEAM-7` (pull request `488`, `9f119458`, 32/32 CI green):**
   - Adding `"mail_wait" => mail::tool_mail_wait(state, args, ctx).await` directly inside `call_tool_with_context` (`crates/cli/src/mcp.rs`, lines `1570–1591`) pushed the combined async future frame past the `2 MiB` test thread stack limit (`mcp::tests::test_submit_tools_argument_validates_and_adds_require_tool_placement` aborted with `SIGABRT` stack overflow in CI run `45915883447` on `ubuntu-latest` `gpu-wgpu`, `unit tests`, and `workspace tests`). The branch also lacked commit `fa3f8a54` (`10..=11` protocol window update in `crates/cli/tests/e2e_opaque_suite.rs`).
   - Fixed in pull request `488` by wrapping `"submit"`, `"shard"`, `"task_result"`, `"doctor"`, and `"mail_wait"` in `Box::pin(...).await` inside `call_tool_with_context` and merging `win2/team-6-grid-mailbox` (`e3e78ce3`).

5. **Protocol 11 child pull requests — `CACHE-1` (pull request `412`, `83c98d56`, 29/32 CI green) and `TEAM-6` (pull request `487`, `e3e78ce3`, 29/32 CI green):**
   - Both pull requests target `win/protocol-11-train` (pull request `386`, design `0098` Option A), where `PROTOCOL_VERSION_CURRENT` is already `11`. On GitHub Actions, `.github/workflows/ci.yml` fetches `github.base_ref` (`win/protocol-11-train`) as `refs/remotes/ci/wire-layout-base`, causing `wire_layout_tests::wire_layout_file_bumps_version_when_body_differs_from_origin_master` to compare `11 == 11` and fail in `unit tests` across all three operating systems.
   - Locally against `origin/master` (protocol `10`), all `7/7` `wire_layout_tests` pass on both branches, and all `29` non-skipped CI jobs outside the three `unit tests` wire-layout checks (including `workspace tests` on Linux, macOS, and Windows) pass. Both clear as soon as pull request `386` merges to `master` and pull requests `412` and `487` retarget their base branch to `master`.

6. **Conflicting draft pull requests from `2026-11-19`:**
   - Pull request `384` (`mac/eco-9-participant-quotas`, `ECO-9` / `ENROLL-1c` step 2, store format `5`): has merge conflicts with `master`. Its only `2026-11-19` failure (`agent bridge (windows-latest)`, `tests/test_campaign_driver.py:595` `AssertionError: 2 != 3`) was the pre-`TEST-67` Windows log-append flake fixed on `master` in pull request `394`.
   - Pull request `379` (`mac/net-10-contribution-credits`, `NET-10` Option B, `32/32` green before conflicts): has merge conflicts with `master`.
   - Pull request `377` (`mac/net-9-contributor-controls`, design `0095`): has merge conflicts and `windows-latest` failures, and is **superseded** by accepted [design 0113](../design/0113-contributor-controls.md) (`NET-9a` pull request `478` and `NET-9b` pull request `481`, both `32/32` green). Owner should close pull request `377`.

7. **Failing Dependabot pull requests:**
   - Pull request `346` (`sysinfo` `0.38.4 -> 0.40.4`): blocked by workspace MSRV policy ([stability-0.4.x-handoff.md](stability-0.4.x-handoff.md) S10 rule 1). Every `sysinfo` release from `0.39.0` through `0.40.4` declares `rust-version = "1.95"`, which exceeds workspace MSRV `1.91` (`Cargo.toml`), so `sysinfo` must stay on `0.38.4` until the owner decides to raise workspace MSRV to `>= 1.95`. It also breaks compilation across Linux, macOS, and Windows because `sysinfo::System::host_name()` now returns `Result<String, sysinfo::Error>` instead of `Option<String>` (`crates/core/src/capabilities.rs:771, 2690`) and `sysinfo` constructors/API calls return `Result` (affecting `refresh_memory`, `total_memory`, `refresh_processes`, and `process`), and triggers `fuzz/Cargo.lock` and `cargo deny` mismatches.
   - Pull request `142` (`tokio-tungstenite` `0.24.0 -> 0.29.0`): breaks compilation across Linux, macOS, and Windows in `crates/agent_mesh/src/client.rs` (lines `385`, `480`, `519`) because `WsMessage::Text(...)` changed from `String` to `Utf8Bytes`.
   - Pull request `345` (`actions/download-artifact` `4.3.0 -> 8.0.2`): `40/41` jobs passed; `clippy (macos-latest)` (job `134862320486`) returned `BlobNotFound` (`404`) from an unacquired/stale runner. Needs rebase/rerun plus action commit-SHA pin verification (`@<sha> # vX.Y.Z` per [CLAUDE.md](../../CLAUDE.md)).
   - Pull request `343` (`actions/upload-artifact` `4.6.2 -> 7.0.2`): `40/41` jobs passed; `sec5 hardened runner (macos-latest)` hit the pre-`TEST-80` `test_bug10_3d_and_blender_refuse_oversized_sparse_output_without_reading` flake fixed on `master` in pull request `402`. Needs rebase/rerun plus action commit-SHA pin verification.

### 2. Owner merge and release order

Merge pull requests in the order below once owner review approves each group (22 open pull requests are already green across all CI checks):

1. **Close superseded pull request:**
   - Close pull request `377` (`NET-9` old draft; replaced by [design 0113](../design/0113-contributor-controls.md), pull request `478`, and pull request `481`).

2. **Independent `0.4.7`, test/bug fixes, guides, and records (all `32/32` green):**
   - Fixes and docs: `500` (`TEST-103`), `501` ([ROADMAP.md](../ROADMAP.md)), `486` (`BUG-36`).
   - `0.4.7` scope: `478` (`NET-9a`), `481` (`NET-9b`), `499` (`TEST-25` 24h record), and `497` (`HOST-1`, once benchmark draft is ready).
   - Independent design docs and guides: `490`, `491`, `493` (`ADOPT-4`), `369` (`R21` part 1 reading), `440` (`AX-3` design `0109`), `469` (`TRAY` design `0112`).
   - Cut `0.4.7` using [cut-a-release.md](cut-a-release.md) when its target pull requests have landed.

3. **`0.4.8` team coordination train ([design 0111](../design/0111-team-plan-leases-and-verify-gate.md), all `32/32` green — merge base-first):**
   - Merge `475` (`TEAM-1`, `mac/team-1-shared-plan`) into `master`.
   - Retarget `480` (`TEAM-2`) and `482` (`TEAM-3`) onto `master` and merge both.
   - Retarget `484` (`TEAM-4`) onto `master` and merge.
   - Retarget `483` (`TEAM-5`) onto `master` and merge, alongside `485` (first-wave `.oxideswarm/plan.toml`).

4. **`0.4.9` contributor tray:**
   - Merge `494` (`TRAY-1` / `TRAY-4`, `41/41` green) after `469`, `478`, and `481` merge.

5. **`0.5.0` Protocol 11 train (strict sequence; release within 48 hours per design `0076` D1):**
   - Merge `386` (`win/protocol-11-train`, `32/32` green) into `master` first.
   - Retarget `412` (`CACHE-1`) and `487` (`TEAM-6`) onto `master` so `ci/wire-layout-base` compares against `master` (version `10 < 11`), wait for CI green, then merge `412` and `487`.
   - Retarget `488` (`TEAM-7`, `32/32` green) onto `master` after `487` merges, confirm CI green, then merge `488`.

### 3. Work that can be done on a single macOS machine (M1 to M10)

| ID | Work item | Prereq / Branch | Primary files | Output |
|---|---|---|---|---|
| `M1` | Sync and verify pull request `384` (`ECO-9` / `ENROLL-1c` step 2) | Merge `origin/master` | `crates/master/src/`, `docs/BACKLOG.md` | Green PR `384` |
| `M2` | Sync and verify pull request `379` (`NET-10` Option B credits) | Merge `origin/master` | `crates/master/src/`, `docs/BACKLOG.md` | Green PR `379` |
| `M3` | `sysinfo` `0.40.4` upgrade (supersedes PR `346`) | **Blocked:** requires owner MSRV bump (`1.91 -> 1.95`) | `Cargo.toml`, `Cargo.lock`, `fuzz/Cargo.lock`, `crates/core/src/capabilities.rs`, `crates/worker/src/heartbeat.rs` | Blocked report posted on `346`; build PR once MSRV is `>= 1.95` |
| `M4` | `tokio-tungstenite` `0.29.0` upgrade (supersedes PR `142`) | `origin/master` | `Cargo.toml`, `Cargo.lock`, `crates/agent_mesh/src/client.rs`, `crates/agent_mesh/src/hub.rs` | Green PR superseding `142` |
| `M5` | Unblock action-bump PRs `345` and `343` | Owner approval / SHA check | `.github/workflows/*.yml` | SHA-pinned reruns green |
| `M6` | Implement `TOOL-2` tool packs as cached blobs ([design 0110](../design/0110-tools-on-kit-machines.md)) | No wire change | `crates/cli/src/`, `crates/worker/src/`, `docs/reference.md`, `docs/BACKLOG.md` | New PR (`TOOL-2`) |
| `M7` | Implement macOS menu-bar tray app (`TRAY-2` / `TRAY-3`) | Wait for PR `469` and `494` | Tray crate / macOS target, `docs/reference.md`, `docs/BACKLOG.md` | New PR (`TRAY` macOS) |
| `M8` | Implement `AX-3` live output streaming, `logs`, and MCP tasks | Wait for PR `440` and `386` | `crates/{core,master,worker,cli}/src/`, `docs/reference.md` | New PR (`AX-3`, protocol `11`) |
| `M9` | Implement `FEAT-9b` live usable GPU memory reporting ([design 0067](../design/0067-multi-node-llm-serving-and-admission.md)) | No wire change (use `opt:` or extension if needed) | `crates/worker/src/gpu.rs`, `crates/worker/src/wgpu_engine.rs`, `crates/core/src/capabilities.rs` | New PR (`FEAT-9b`) |
| `M10` | Fix `AND-1` Android app build (`MainActivity.kt`, Gradle wrapper, CI) | Android NDK/SDK locally or in CI | `packaging/android/app/`, `.github/workflows/ci.yml` | New PR (`AND-1`, APK in CI) |

Self-contained details for each macOS item:

1. **`M1` — Sync pull request `384` (`mac/eco-9-participant-quotas`):**
   - Check out `mac/eco-9-participant-quotas`, merge `origin/master`, resolve `docs/README.md`, `docs/BACKLOG.md`, and master store/scheduler conflicts while keeping store format `4 -> 5` and revoked-member task cancellation intact.
   - Verify full local Rust gates (`fmt`, workspace `clippy`, `ox-mode doc verify`, `ox-mode test size`, `tests/test_campaign_driver.py`, `cargo test --workspace --lib --locked`, and master/store recovery tests), push (never force-push), and confirm `agent bridge (windows-latest)` passes now that `TEST-67` is on `master`.

2. **`M2` — Sync pull request `379` (`mac/net-10-contribution-credits`):**
   - Check out `mac/net-10-contribution-credits`, merge `origin/master`, resolve conflicts in `docs/README.md`, `docs/BACKLOG.md`, and master dashboard/store files cleanly while preserving zero wire/store changes.
   - Verify full local gates and push cleanly.

3. **`M3` — Supersede Dependabot pull request `346` (`sysinfo` `0.40.4`, follows `S10` in [stability-0.4.x-handoff.md](stability-0.4.x-handoff.md)):**
   - **Blocked on owner MSRV decision:** crates.io metadata confirms every `sysinfo` release in `0.39.0..=0.40.4` declares `rust-version = "1.95"`, which exceeds workspace MSRV `1.91` (`Cargo.toml`). Per `S10` rule 1 ("if it is above the workspace MSRV (1.91), stop and report. Do not raise the MSRV"), do not upgrade `sysinfo` while MSRV remains `1.91` (reported on pull request `346`).
   - Once the owner approves bumping workspace MSRV to `>= 1.95`: update `sysinfo` across all `Cargo.toml` files, regenerate `Cargo.lock` and `fuzz/Cargo.lock`, adapt `crates/core/src/capabilities.rs` (`host_name()` `Result`, memory/process `Result` calls) and `crates/worker/src/heartbeat.rs`, and keep all reported units (cores, RAM MiB, CPU load) unchanged. Note Windows Task Manager parity comparison remains a Windows step if requested by `S10`.

4. **`M4` — Supersede Dependabot pull request `142` (`tokio-tungstenite` `0.29.0`):**
   - Bump `tokio-tungstenite` across `Cargo.toml` / `Cargo.lock` / `fuzz/Cargo.lock`, update `WsMessage::Text(...)` conversions to `Utf8Bytes` (`.into()`) and pattern matches in `crates/agent_mesh/src/{client,hub}.rs` and tests.
   - Run `cargo test --locked -p agent_mesh`, `cargo build -p agent_mesh && python3 tests/test_agent_mesh_rust_hub_cross_interop.py`, `cargo deny check`, and workspace `clippy`/`fmt`.

5. **`M5` — Verify and unblock Dependabot pull requests `345` and `343`:**
   - Check every changed workflow file in pull requests `345` and `343` against the [CLAUDE.md](../../CLAUDE.md) rule requiring full commit SHAs with version comments (`@<sha> # vX.Y.Z`). Update/supersede only if a tag rather than a commit SHA was introduced; otherwise request rerun/rebase after `master` updates.

6. **`M6` — Implement `TOOL-2` (cached tool packs, [design 0110](../design/0110-tools-on-kit-machines.md)):**
   - Wait until `TOOL-1`/`TOOL-3`/`TOOL-4`/`TOOL-5` (`#479`, already on `master`) settle, then add tool-pack packing/unpacking via BLAKE3 cached blobs (`crates/core`, `crates/worker`, `crates/cli`), update `docs/reference.md`, and verify with loopback worker/isolation tests (`RUSTY_GRID_*` temporary `HOME`).

7. **`M7` — Implement `TRAY-2` / `TRAY-3` macOS tray app (design `0112`, after pull requests `469` and `494` merge):**
   - Implement the macOS menu-bar status item and launchd controls matching `TRAY-1` status fields and `NET-9a`/`NET-9b` pause/limits without breaking cross-platform compilation.

8. **`M8` — Implement `AX-3` live output streaming and `logs` (design `0109`, after pull requests `440` and `386` merge):**
   - Build on protocol `11` (`#386`), follow `CLAUDE.md` wire-mirror rules (`Human*`/`Binary*` + 4 `From` impls), update `crates/core/tests/data/wire_layout.txt`, update `docs/reference.md`, and run `ox-mode test size`.

9. **`M9` — Implement `FEAT-9b` live usable GPU memory reporting ([design 0067](../design/0067-multi-node-llm-serving-and-admission.md)):**
   - Implement the cross-platform live GPU memory probe API and macOS Metal / `wgpu` reporting path with unit tests; Windows DXGI/CUDA verification follows on the Windows machine.

10. **`M10` — Implement `AND-1` Android app build fix (`packaging/android/app`):**
    - Add the missing `WifiManager` import in `packaging/android/app/.../MainActivity.kt:317`, regenerate a valid `gradle-wrapper.jar` and `gradlew.bat`, verify `./gradlew assembleDebug` (plus `packaging/android/build_android_jni.sh`) packages `lib/arm64-v8a/liboxideworker.so`, and add the CI build job; emulator sign-in test (`oxideswarm workers`) stays with the owner.

Secondary backlog items feasible on a single macOS machine once `0.4.7`–`0.5.0` land: `ECO-5` (Homebrew formula / container definitions), `ECO-6` (client SDKs), and `ECO-7` (coding-agent/CI integrations).

### 4. Work that cannot be done on a single macOS machine

| Blocker category | Items | Reason |
|---|---|---|
| Requires Windows 11 hardware / runner | `TEST-104`, `HOST-1` Windows decode benchmark, `TRAY-4` Windows fullscreen check, `S10` Windows Task Manager telemetry check | Exercises Windows AppContainer (`win_task`/`win_cmd_task`), DX12/CUDA drivers, or Win32 fullscreen/Task Manager APIs |
| Requires `2+` physical machines or separate networks | `TEST-24` step 2 (`lan-quic`, `quic-relay`), `TEST-25` 24-hour 3-machine run, `LINK-1`, `USB-1c`, `SCHED-4` live hardware batch, `AX-2` 3-machine `Measure M1`, `APP-1`, `APP-4`/`APP-5`/`APP-6`, `BENCH-3` to `BENCH-7`, `R14` to `R18`, `R20` (Linux), `R21` part 2 | Needs two physical machines, separate networks (so `iroh` does not upgrade to direct LAN), a Linux GPU host, or cross-machine P2P tickets |
| Requires owner decision or external action | Merging any pull request, closing `#377`, cutting/signing releases (`0.4.7` to `0.5.0`, `LV-5`, `LV-15`), `ADOPT-1` user study, `LV-10` Zenodo DOI, `LV-14` GitHub community/license check | Owner-only repository/release permissions, live human studies, or unmade `Q*` decisions in [BACKLOG.md](../BACKLOG.md) |

## Verify

On a single macOS machine, run the documentation hygiene checks from the worktree root with `CARGO_TARGET_DIR` pointing at the shared target directory (`<MAIN_TARGET_DIR>`):

```bash
git diff --check
python3 tests/test_m1_challenger_hygiene.py
CARGO_TARGET_DIR=<MAIN_TARGET_DIR> cargo run --locked -p rusty_grid_cli --bin ox-mode -- doc verify
```

Expected result:
- `git diff --check` exits `0` with no output.
- `tests/test_m1_challenger_hygiene.py` reports `0 broken internal links or anchors detected.` and `Ran 5 tests ... OK`.
- `ox-mode doc verify` exits `0` and prints `Status: [PASSED]`.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `wire_layout_file_bumps_version_when_body_differs_from_origin_master` fails on `#412` or `#487` in CI with `PROTOCOL_VERSION_CURRENT is still 11 (recorded: 11)` | `.github/workflows/ci.yml` compares against `github.base_ref` (`win/protocol-11-train`, already `11`), while `origin/master` is `10` | Keep Option A: do not bump to `12`; merge `#386` into `master` first, then retarget `#412` and `#487` onto `master` |
| `cargo` waits on a file lock across worktrees | Two builds shared `<MAIN_TARGET_DIR>` at the same time | Run only one `cargo` command at a time when sharing `CARGO_TARGET_DIR` |
| Local E2E test fails auth or corrupts cluster secret | Child process read real `~/.oxideswarm` | Pass isolated temporary `HOME`, `USERPROFILE`, and `OXIDESWARM_HOME` directories via `Command::env` |
| `ox-mode test size` fails on a modified file | Production lines before the first `#[cfg(test)]` exceeded `3,000` lines | Split cohesive submodules under the same crate without expanding `scripts/rust-file-size-allowlist.txt` |
| `ox-mode doc verify` or hygiene test reports a broken relative link | Link targets an unmerged file on another branch | Name unmerged design documents in plain text with their pull request number until that pull request merges |
