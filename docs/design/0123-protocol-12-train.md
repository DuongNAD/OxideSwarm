# 0123: Protocol 12 train (shared 0.5.0 wire base)

Status: Draft
Created: 2026-12-08    Updated: 2026-12-14

## Summary

Establishes the base of the shared protocol 12 train (`0.5.0` per Q101 and the owner's 2026-12-08 Option A decision): bumps `PROTOCOL_VERSION_CURRENT` to `12` and `PROTOCOL_VERSION_MIN_COMPATIBLE` to `11`, promotes release `v0.4.10`'s Protocol 11 wire layout (byte-identical to `v0.4.9`) to `crates/core/tests/data/wire_layout_previous.txt`, updates `wire_layout_file_bumps_version_when_body_differs_from_origin_master` so follow-on pull requests sharing an unreleased protocol bump compare against the latest `v*` release tag (`v0.4.10`) rather than the unreleased base branch ([design 0076](0076-protocol-compatibility-and-release-train.md) D1 rule 3), and holds until the owner opens the 48-hour release window for `0.5.0` (`#668` -> `#516` `AX-3b` -> `#412` `CACHE-1`).

## Context

- [Design 0098](0098-protocol-11-train.md) (`#386`) merged Protocol `11` (`BUG-22`) onto `master`, shipping in `v0.4.9` under the 48-hour release rule of [design 0076](0076-protocol-compatibility-and-release-train.md) D1.
- Four `0.5.0` wire pull requests were originally stacked on `#386` at Protocol `11` (`#516` `AX-3`, `#412` `CACHE-1`, `#487` `TEAM-6`, `#488` `TEAM-7`). Once `v0.4.9` tags Protocol `11`, any additional wire change must bump `PROTOCOL_VERSION_CURRENT` above `11`.
- Previously, `wire_layout_tests.rs` always compared `crates/core/tests/data/wire_layout.txt` against `origin/master` (or CI's `github.base_ref`), which would force a 12 -> 13 -> 14 -> 15 version chain if the four pull requests merged sequentially before `v0.5.0`.
- On 2026-12-08, the owner chose **Option A**: one shared **Protocol 12** (`CURRENT = 12`, `MIN = 11`) anchored to `v0.4.9` (`wire_layout_previous.txt`), with `wire_layout_tests.rs` comparing against the latest `v*` release tag whenever the base branch already carries an unreleased protocol bump (`base_ver > tag_ver`).

## Goals

- **G1:** Advance the wire window to `11..=12` (`PROTOCOL_VERSION_CURRENT = 12`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 11`) so `v0.4.9` (`protocol 11`) workers and clients stay compatible during a master-first rolling upgrade to `0.5.0`, while `v0.4.0`–`v0.4.8` (`protocol 10`) peers are refused cleanly with `IncompatibleVersion(10)`.
- **G2:** Implement [design 0076](0076-protocol-compatibility-and-release-train.md) D1 rule 3 in `crates/core/src/wire_layout_tests.rs` and `.github/workflows/ci.yml`: when the base branch already carries an unreleased bump (`base_ver > latest_release_tag_ver`), compare `wire_layout.txt` (and validate `UPDATE_WIRE_LAYOUT=1`) against the latest `v*` release tag (`v0.4.9`), automatically returning to `origin/master` as soon as `v0.5.0` tags Protocol `12`.
- **G3:** Keep the base pull request in **Draft** until `v0.4.9` is tagged and `#516` (`AX-3`) is ready, then merge the base and follow-on Protocol 12 pull requests inside one 48-hour release window for `0.5.0`.

## Non-goals

- Adding `AX-3`, `CACHE-1`, `TEAM-6`, or `TEAM-7` message variants or fields in this base pull request (each ships in its own pull request on top of this base).
- Merging Protocol `12` to `master` before `v0.4.9` is tagged.
- Allowing `protocol 10` (`v0.4.0`–`v0.4.8`) peers onto a `protocol 12` master; operators must upgrade `proto:10` peers to `0.4.9` (`protocol 11`) before upgrading the master to `0.5.0`.

## Design

### D1 Protocol 12 version window and v11 peer compatibility

- **`crates/core/src/protocol.rs`:**
  - `PROTOCOL_VERSION_CURRENT` moves from `11` to `12`.
  - `PROTOCOL_VERSION_MIN_COMPATIBLE` moves from `10` to `11`.
  - All base message layouts match Protocol `11` (`v0.4.9`), so `ClientResponse::for_peer(11)` and `serialize_client_response_for_peer(..., 11)` preserve `ClusterStatus.cancelled_tasks` verbatim and echo version `11`.
- **Refusal-only legacy decoders (`crates/core/src/protocol/codec.rs`):**
  - `LegacyV10BinaryClientResponse`, `LegacyV9BinaryClientMessage`, `LegacyV6ToV8BinaryClientMessage`, and `LegacyV5BinaryClientMessage` remain as refusal-only `Deserialize` decoders so out-of-window peers (`<= 10`) receive a clear `Incompatible protocol version <n> (server accepts 11..=12)` error instead of an opaque bincode decode error.
  - Test helpers `serialize_v11_client_message` and `deserialize_message_as_v11` replace the v10 test helpers, and `tests/window_v11_peers.rs` replaces `tests/window_v10_peers.rs` (verifying v11 workers/clients across both codecs and clean refusal of v10 peers).

### D2 Release-tag baseline rule (`0076 D1` rule 3)

- **`crates/core/src/wire_layout_tests.rs`:**
  - Adds `parse_release_tag_semver`, `latest_release_tag_from_list`, `select_effective_baseline`, and `resolve_wire_layout_release_tag_ref` (checking `WIRE_LAYOUT_RELEASE_TAG_REF`, then CI ref `refs/remotes/ci/wire-layout-release`, then the highest `v<major>.<minor>.<patch>` git tag containing `crates/core/tests/data/wire_layout.txt`).
  - When `base_ver > tag_ver` (base branch already bumped above the latest release tag), `check_wire_layout_against_git_baseline` compares the PR's `wire_layout.txt` against `<release_tag>:crates/core/tests/data/wire_layout.txt`, and `UPDATE_WIRE_LAYOUT=1` validates against `<release_tag>` as well.
  - When `base_ver == tag_ver` (normal released state before the train starts and immediately after `v0.5.0` tags Protocol `12`) or when no release tag is available, validation falls back fail-closed to the base branch ref.
- **`.github/workflows/ci.yml`:**
  - In `unit tests` (`verify wire_layout.txt version bump against baseline`), fetches the highest `v<major>.<minor>.<patch>` tag shallowly into `refs/remotes/ci/wire-layout-release` alongside `refs/remotes/ci/wire-layout-base` so shallow PR checkouts enforce D1 rule 3 identically on Linux, macOS, and Windows.

### D3 Golden wire layouts and follow-on Protocol 12 pull requests

- `crates/core/tests/data/wire_layout_previous.txt` is promoted verbatim (LF-only) from `v0.4.9`'s `crates/core/tests/data/wire_layout.txt` (`# protocol_version: 11`, `# protocol_version_min_compatible: 10`).
- `crates/core/tests/data/wire_layout.txt` is regenerated for `# protocol_version: 12` and `# protocol_version_min_compatible: 11`.
- Planned follow-on pull requests sharing Protocol `12` (`0.5.0`):
  - `#516` (`AX-3` live output streaming, `oxideswarm logs`, and MCP tasks)
  - `#412` (`CACHE-1` opt-in content-addressed action cache)
  - `#487` (`TEAM-6` durable grid mailbox)
  - `#488` (`TEAM-7` wake-ups)
- Each follow-on pull request appends new variants last, adds any required `for_peer(11)` / v11 mirror handling if it touches an existing variant, keeps `wire_layout_previous.txt` pinned verbatim to `v0.4.9`, and refreshes `wire_layout.txt` under `# protocol_version: 12`.

## Compatibility & Security

- **Window:** `11..=12`. `0.4.9` (`protocol 11`) workers and clients stay compatible with a `0.5.0` (`protocol 12`) master; `0.4.0`–`0.4.8` (`protocol 10`) peers are refused cleanly until upgraded to `0.4.9`.
- **Upgrade order:** Upgrade any `proto:10` peers to `0.4.9` first, stop the master cleanly so `--state-dir` compacts, upgrade and restart the master to `0.5.0` first, then roll `0.4.9` (`proto:11`) workers and clients (`DEPLOYMENT.md` section 3.5).
- **Security:** Keeps all refusal-only legacy decoders strict, preserves the bincode no-`skip_serializing_if` invariant, and fails closed to the base branch whenever no release tag is available.

## Test plan

- `cargo +1.96.0 test --locked -p rusty_grid_core --lib` (`wire_layout_tests`, `window_tests`, `version_and_aead_tests`, `protocol::tests`).
- `cargo +1.96.0 test --locked -p rusty_grid_master --test window_v11_peers` and `session::tests::test_multiplexed_v11_worker_gets_v11_on_both_lanes`.
- `cargo +1.96.0 test --locked -p rusty_grid_cli --test e2e_opaque_suite f3_t1_protocol_rs_defines_11_to_12_window -- --exact`.
- `cargo +1.96.0 clippy --locked --workspace --all-targets -- -D warnings`, `--no-default-features`, `fmt`, and `tests/test_m1_challenger_hygiene.py`.

## Status log

- 2026-12-08: Claimed `design 0123` (`claims/design/0123__win__20261208T022338427108Z__fabaa688.json`) and drafted the Protocol `12` train base on `win/protocol-12-train` per the owner's 2026-12-08 Option A decision (`CURRENT = 12`, `MIN = 11`, `v0.4.9` in `wire_layout_previous.txt`, `0076 D1` rule 3 release-tag baseline in `wire_layout_tests.rs` and `.github/workflows/ci.yml`). Held in Draft until `v0.4.9` is tagged and `#516` (`AX-3`) is ready.
- 2026-12-14: Synced onto post-`v0.4.10` `master` (`v0.4.10 @ b7ecdc02` carries the identical Protocol `11` `wire_layout.txt`), moved `PREVIOUS_PROTOCOL_RELEASE` to `v0.4.10`, and confirmed `wire_layout_previous.txt` matches `v0.4.10:crates/core/tests/data/wire_layout.txt` byte-for-byte (`0.5.0` window kit `WC3` / `E8`).
- 2026-12-20: Synced onto post-`v0.4.11` `master`, moved `PREVIOUS_PROTOCOL_RELEASE` to `v0.4.11`, aligned `tests/test_release_skew.py` and `crates/cli/tests/e2e_opaque_suite.rs`, and confirmed `wire_layout_previous.txt` matches `v0.4.11:crates/core/tests/data/wire_layout.txt` byte-for-byte (`GW1`).
