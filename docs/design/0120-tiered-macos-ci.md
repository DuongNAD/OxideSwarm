# 0120: Tiered macOS CI for Pull Request Throughput (`CI-3`)

Status: Draft (`CI-3`, claimed as prompt item `CI-1` in `PROMPTS_2026-12-06-overnight.md` UPDATE 2026-12-06 16:05 UTC; `CI-1` closed in PR 306 and `CI-2` closed in PR 540)
Created: 2026-12-06    Updated: 2026-12-06

## Summary

Cuts hosted `macos-latest` CI demand on code pull requests by ~65–70% in runner-minutes and 33% in concurrent runner slots (`6 -> 4` macOS jobs per code PR) without weakening Linux, Windows, or macOS-specific pull-request checks, and without weakening release/mainline coverage. Code pull requests continue running the full Linux and Windows test matrices plus a focused macOS PR tier (`clippy`, `--workspace --lib`, macOS Seatbelt `test_feat3_os_isolation`, `sec5-hardened-runner`, and `agent-bridge` including `/bin/bash 3.2` `test_launcher_scripts.py`), while the full macOS `workspace-test`, `gpu-wgpu (macos-latest)`, and Wave 2/3 E2E suites run on pushes to `master`, pushes to `release/*`, and `workflow_dispatch`. The single branch-protection gate `ci required` continues to mean "every job this event runs is green."

## Context

[Design 0116](0116-cut-macos-ci-load.md) (`CI-2`, PR 540) eliminated macOS/Windows runs on docs-only PRs, gated Darwin release builds off PRs, folded `launcher scripts (macos-latest)` into `agent bridge (macos-latest)`, and introduced the single `ci required` branch-protection gate.

With three coding agents working concurrently on 2026-12-06, code PRs still saturated GitHub Actions' limited `macos-latest` runner pool because every code PR spawned **6** `macos-latest` jobs consuming **~50.5 macOS runner-minutes per PR**:

- `workspace tests (macos-latest)`: mean **22.1 min** (`43.8%` of macOS budget)
- `unit tests (macos-latest)`: mean **14.1 min** (`27.9%` of macOS budget — of which `9.0 min` on run `47661241149` was Wave 2/3 E2E + `--features 3d` + Python mesh interop, already covered on `ubuntu-latest` on every PR)
- `agent bridge (macos-latest)`: mean **5.6 min** (`11.1%`, includes `/bin/bash 3.2` `test_launcher_scripts.py`)
- `clippy (macos-latest)`: mean **3.7 min** (`7.3%`)
- `gpu-wgpu (macos-latest)`: mean **3.4 min** (`6.7%`)
- `sec5 hardened runner (macos-latest)`: mean **1.6 min** (`3.2%`)

As a result, code PRs waited **28–46 minutes** in the macOS queue (`60–104 min` wall-clock end-to-end), and the `0.4.8` `master` push run `47652630974` (`Q108` Run 1 on `93664f53`) waited **> 2.5 hours** (`13:33 UTC -> 16:06 UTC`) before starting.

### Measured Before-`CI-3` Baseline (10 Completed Code PR Runs)

Measured via the GitHub Actions API on the 10 most recent completed `success` code PR runs of `.github/workflows/ci.yml` prior to `CI-3`:

| Run ID | Branch | Wall (m) | macOS Exec Sum (m) | `workspace` (m) | `unit` (m) | `bridge` (m) | `clippy` (m) | `gpu-wgpu` (m) | `sec5` (m) | Max macOS Queue (m) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `47661241149` | `win2/upd-1c-usb-kit-update` | 74.5 | 55.9 | 24.9 | 15.2 | 6.0 | 4.3 | 3.8 | 1.7 | 45.6 |
| `47660058684` | `win/bug-47-acl-manifest-race` | 83.9 | 49.3 | 22.9 | 13.2 | 5.5 | 2.4 | 3.6 | 1.7 | 43.1 |
| `47654165361` | `mac/bug-45-macos-fork-notify-once` | 104.2 | 41.6 | 14.3 | 14.7 | 5.3 | 2.7 | 2.8 | 1.8 | 28.1 |
| `47653411846` | `win2/d6-core-lease-and-discovery-overflow` | 60.1 | 52.2 | 24.7 | 13.7 | 5.8 | 3.4 | 3.8 | 0.8 | 30.8 |
| `47652339272` | `win2/h1-cov-scheduler` | 68.0 | 53.4 | 23.7 | 15.2 | 5.6 | 4.0 | 3.3 | 1.6 | 43.6 |
| `47648116169` | `win2/h1-cov-queue` | 33.6 | 48.4 | 18.5 | 14.2 | 5.7 | 4.5 | 3.7 | 1.8 | 4.2 |
| `47643843800` | `win2/w3-mutants-protocol` | 32.4 | 46.8 | 20.7 | 14.0 | 5.7 | 3.6 | 1.6 | 1.2 | 3.9 |
| `47638460847` | `win2/w3-mutants-protocol` | 31.3 | 53.5 | 23.2 | 14.3 | 5.8 | 5.1 | 3.4 | 1.7 | 3.9 |
| `47629442860` | `win2/w3-mutants-task` | 89.1 | 53.6 | 24.9 | 14.6 | 5.7 | 3.1 | 3.6 | 1.7 | n/a (rerun) |
| `47624326762` | `win2/w3-mutants-cluster-auth` | 31.1 | 50.4 | 22.9 | 11.9 | 5.4 | 4.2 | 4.0 | 2.0 | 3.5 |
| **Summary** | **Mean / Median** | **60.8 / 64.0** | **50.5 / 51.3** | **22.1** | **14.1** | **5.6** | **3.7** | **3.4** | **1.6** | **23.0 / 28.1** (max `45.6`, 9 non-rerun) |

Breakdown of `unit tests (macos-latest)` on run `47661241149` (`15.2 min` total):
- Setup (`checkout`, `rust-toolchain`, `rust-cache`) + `wire_layout` check: `58 s`
- `cargo test --workspace --lib --locked`: `300 s` (`5.0 min`)
- `test_sec6_mesh_sandbox` (`45 s`) + `agent_mesh` Python interop (`55 s`) + Wave 2 E2E (`198 s`) + Wave 3 E2E `--features 3d` (`244 s`): **`542 s` (`9.0 min`)**

## Goals

- **G1.** Code pull requests run the **full** Linux and Windows CI matrices unchanged, plus a **reduced macOS PR set**: `rustfmt` (Ubuntu), `clippy (macos-latest)`, `unit tests (macos-latest)` (`wire_layout` + `--workspace --lib` + macOS Seatbelt `test_feat3_os_isolation`), `sec5 hardened runner (macos-latest)`, and `agent bridge (macos-latest)` (which runs `/bin/bash 3.2` `tests/test_launcher_scripts.py`).
- **G2.** Pushes to `master`, pushes to `release/*`, and `workflow_dispatch` runs execute the **full three-OS matrix** including `workspace tests (macos-latest)`, `gpu-wgpu (macos-latest)`, `--features 3d` clippy/sec5 checks, and Wave 2/3 E2E on macOS.
- **G3.** `ci required` continues to require `"success"` on every upstream job without any branch-protection rule change, because every matrix output remains non-empty on every event.
- **G4.** Docs-only PR behavior from [design 0116](0116-cut-macos-ci-load.md) (`0` macOS / `0` Windows jobs) and fail-closed path classification remain unchanged.
- **G5.** Preserve all existing static workflow contracts (`test_ci_changes.py`, `test_launcher_scripts.py`, `test_endurance_harness.py`, `test_release_skew.py`, `e2e_opaque_suite.rs`, `test_every_non_rust_file_in_tests_is_named_by_a_runner`, and 40-hex `uses:` pinning).

## Non-goals

- Removing or weakening any Linux (`ubuntu-latest`) or Windows (`windows-latest`) check on pull requests.
- Altering scheduled weekly runs (`audit`, `fuzz`, `miri`, `p2p-wan-relay`, `endurance`), `release.yml`, or branch protection settings.
- Dropping macOS Seatbelt isolation, `sec5-hardened-runner`, or `/bin/bash 3.2` launcher checks from pull requests.

## Design

### D1. Extended `scripts/ci_changes.py` matrix outputs (`os_workspace`, `macos_tier`)

`scripts/ci_changes.py` retains `docs_only`, `os_all`, and `os_unix` and adds two outputs:

| Event / Classification | `docs_only` | `os_all` | `os_unix` | `os_workspace` | `macos_tier` |
|---|---|---|---|---|---|
| `pull_request` + allowlisted doc paths only | `"true"` | `["ubuntu-latest"]` | `["ubuntu-latest"]` | `["ubuntu-latest"]` | `"none"` |
| `pull_request` + any non-doc path (or ambiguous/empty diff, fail-closed) | `"false"` | `["ubuntu-latest", "macos-latest", "windows-latest"]` | `["ubuntu-latest", "macos-latest"]` | `["ubuntu-latest", "windows-latest"]` | `"pr-reduced"` |
| `push` (`master`, `release/*`), `workflow_dispatch`, or any unknown event (fail-closed) | `"false"` | `["ubuntu-latest", "macos-latest", "windows-latest"]` | `["ubuntu-latest", "macos-latest"]` | `["ubuntu-latest", "macos-latest", "windows-latest"]` | `"full"` |

### D2. Workflow triggers and macOS job tiering (`.github/workflows/ci.yml`)

1. **Release branch coverage:** `on.push.branches` becomes `[master, 'release/*']` so release validation branches (such as `release/0.4.8-q108`) run the full `macos_tier=full` matrix automatically and are never auto-cancelled (`cancel-in-progress: ${{ github.event_name == 'pull_request' }}`).
2. **`workspace-test` and `gpu-wgpu`:** switch their matrix from `needs.changes.outputs.os_all` to `needs.changes.outputs.os_workspace`. On code PRs they run on `ubuntu-latest` and `windows-latest`; on `master`, `release/*`, and `workflow_dispatch` they run on all three OSes including `macos-latest`.
3. **`test` (`unit tests`) on `macos-latest`:**
   - Always runs `wire_layout` check and `cargo test --workspace --lib --locked`.
   - When `matrix.os == 'macos-latest' && needs.changes.outputs.macos_tier == 'pr-reduced'`, runs `cargo test -p rusty_grid_worker --test test_feat3_os_isolation --locked` so macOS Seatbelt OS isolation stays enforced on every code PR (avoiding double-execution when `macos_tier == 'full'` already runs `workspace-test (macos-latest)`).
   - Gates `setup-python` / `websockets`, `test_sec6_mesh_sandbox`, Python mesh interop, Wave 2 E2E, and Wave 3 E2E (`--features 3d`) on `macos-latest` to `macos_tier == 'full'` while leaving Linux and Windows steps completely unchanged.
4. **`clippy` and `sec5-hardened-runner` on `macos-latest`:**
   - Keep `cargo clippy --workspace --all-targets --locked -- -D warnings`, `--features otel`, and `cargo test -p rusty_grid_worker --test test_sec5_hardened_runner --locked` on every code PR.
   - Gate the frozen `--features 3d` compile steps on `macos-latest` to `macos_tier == 'full'` (Linux and Windows still run them on every code PR).
5. **`agent-bridge (macos-latest)`:** unchanged — continues running `tests/test_agent_bridge.py`, `tests/test_ci_changes.py`, `/bin/bash 3.2` `tests/test_launcher_scripts.py`, and Python simulation/hygiene suites on every code PR.
6. **`ci-required`:** unchanged — aggregates all 11 upstream jobs and fails unless every one exits `"success"`.

### Expected Before / After macOS Demand per Code PR

| Metric | Before (`CI-2`) | After (`CI-3`) | Delta |
|---|---:|---:|---:|
| `macos-latest` runner jobs / code PR | `6` | **`4`** | **`-33%`** |
| `macos-latest` runner-minutes / code PR (est.) | `50.5 min` (mean) | **`~15–17 min`** | **`~-67%` to `-70%`** |
| `macos-latest` jobs / `master`, `release/*`, `workflow_dispatch` | `6` | `6` (full) | `0%` (unchanged) |
| `ubuntu-latest` and `windows-latest` PR checks | Full | Full | `0%` (unchanged) |

### Post-Merge Measurement Plan

After `CI-3` merges, measure the next 10 completed `success` code PR runs using the same GitHub Actions API query and record the post-merge before/after table (wall-clock time, macOS exec sum, and peak macOS queue wait) in this design's Status log and `docs/BACKLOG.md`.

## Security & Risk Analysis

- **Workflow supply chain:** no new third-party actions, permissions, or secrets are added; every `uses:` stays pinned to its 40-hex commit SHA (`LV-5`).
- **Risk of macOS integration regressions landing on `master`:** mitigated by keeping macOS `clippy`, `--workspace --lib`, macOS Seatbelt `test_feat3_os_isolation`, `sec5-hardened-runner`, and `/bin/bash 3.2` `test_launcher_scripts.py` on every code PR, plus running full `workspace-test (macos-latest)` on every `master` push, `release/*` push, and `workflow_dispatch` (and mandatory local macOS testing by `agent-mac-ag` on macOS-touching PRs per rule U1).
- **Fail-closed guarantee:** any non-PR event or missing `GITHUB_EVENT_NAME` resolves to `macos_tier="full"` and `os_workspace=ALL_OS`.

## Test Plan

- `python3 tests/test_ci_changes.py`: verifies `compute_outputs` for all 7 event/path combinations (`docs_only`, `os_all`, `os_unix`, `os_workspace`, `macos_tier`), temporary git merge-commit CLI runs, and static `.github/workflows/ci.yml` + `release.yml` contract assertions.
- Existing static/CI suites: `tests/test_ci_push_runs.py`, `tests/test_release_skew.py`, `tests/test_endurance_harness.py`, `tests/test_launcher_scripts.py` (`test_windows_ci_feat3_dedup_cannot_drop_step7_or_new_tests`), `tests/test_m1_challenger_hygiene.py`, `cargo test --locked -p rusty_grid_master --lib test_every_non_rust_file_in_tests_is_named_by_a_runner`, and `cargo test --locked -p rusty_grid_cli --test e2e_opaque_suite` (`s5a`, `s5b`, `f3_t1`, `f3_t2`).

## Work Items

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| CI-3 | Tiered macOS CI: reduced macOS PR set (`clippy`, `--lib`, Seatbelt `test_feat3_os_isolation`, `sec5`, `agent-bridge`/launchers), full `workspace-test` + `gpu-wgpu` on `master`/`release/*`/`workflow_dispatch`, `ci required` preserved, 10-PR before/after queue measurement | `.github/workflows/ci.yml`, `scripts/ci_changes.py`, `tests/test_ci_changes.py`, `docs/design/0120-tiered-macos-ci.md`, `docs/README.md`, `docs/BACKLOG.md`, `CHANGELOG.md` | Draft `[C]` PR passes `ci required` with reduced macOS tier, coordinator merges, and 10 post-merge PR runs confirm queue reduction | Planned |

## Status Log

- 2026-12-06: Claimed `CI-3` and `design 0120` (`agent-mac-ag`), measured 10-PR baseline (`50.5 min` mean macOS exec sum, `23.0 min` mean / `45.6 min` max macOS queue wait, `60.8 min` mean wall-clock), drafted design `0120` and implemented `CI-3` in Draft `[C]` branch `mac/ci-3-tiered-macos-ci`.
- 2026-12-07: Split design `0120` (`docs/design/0120-tiered-macos-ci.md`, `docs/README.md`, `docs/BACKLOG.md`) docs-first onto `agent-mac-ag/docs-batch-2026-12-07`; workflow/script implementation remains staged on `mac/ci-3-tiered-macos-ci` for a code slot after M2/M3.
