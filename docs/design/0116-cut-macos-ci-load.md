# 0116: Cut macOS CI load with docs filtering, release target gating, and script-job folding

Status: Implemented (CI-2 merged in pull request 540; cut-a-release.md synced in pull request 557)
Created: 2026-12-02    Updated: 2026-12-05

## Summary

Cuts hosted `macos-latest` and `macos-15-intel` CI demand (`CI-2`, queued as `M1` / `CI-1` in the 2026-12-03 day queue) without weakening Linux, macOS, or Windows code checks. Pull requests that touch only Markdown docs or recorded benchmark results skip macOS and Windows jobs while still running all Linux checks and reporting one stable `ci required` gate. Dependency/release pull requests drop the four Darwin release builds (keeping them on `master` pushes, `v*` tags, and `workflow_dispatch`), and `launcher scripts (macos-latest)` is folded into `agent bridge (macos-latest)`.

## Context

On `master` at commit `6009bc87`, `.github/workflows/ci.yml` and `.github/workflows/release.yml` scheduled `7` `macos-latest` jobs on every pull request and `11` macOS jobs (`9` `macos-latest` plus `2` `macos-15-intel`) whenever `Cargo.toml`, `Cargo.lock`, or `.github/workflows/release.yml` changed:

- `clippy (macos-latest)`
- `gpu-wgpu (macos-latest)`
- `unit tests (macos-latest)`
- `workspace tests (macos-latest)`
- `sec5 hardened runner (macos-latest)`
- `launcher scripts (macos-latest)`
- `agent bridge (macos-latest)`
- In `release.yml` on PRs touching manifests or `release.yml`: `build (aarch64-apple-darwin)`, `build (aarch64-apple-darwin gpu)`, `build (x86_64-apple-darwin)`, `build (x86_64-apple-darwin gpu)`

Because GitHub Actions grants very few concurrent macOS runners to the repository, queues backed up to 35 queued runs behind docs PRs, Dependabot updates, and stacked feature branches. Two constraints shape the fix:

1. **No new third-party actions (`LV-5`).** Every `uses:` entry in both workflows pins a 40-hex commit SHA; change detection uses standard library Python in `scripts/ci_changes.py`.
2. **Branch protection required checks (`master`).** GitHub branch protection currently requires 21 per-OS check contexts (including `launcher scripts (macos-latest)` and 6 other `(macos-latest)` checks, plus 5 `(windows-latest)` checks). Omitting a workflow with `on.pull_request.paths` leaves required checks stuck in `Expected`, whereas shrinking the matrix via `fromJson(needs.changes.outputs.*)` lets `ci required` aggregate the exact upstream job outcomes safely.

## Goals

- **G1.** Docs-only PRs (`*.md`, `docs/**`, `benchmarks/**/results/**`) run `0` macOS and `0` Windows CI jobs and never trigger `release.yml`, while continuing to run `rustfmt`, Ubuntu Rust/Python/hygiene checks, `cargo audit`, and `cargo deny`.
- **G2.** Code PRs (`master` pushes, `workflow_dispatch`, and any non-allowlisted file change) fail closed to the full Linux + macOS + Windows test matrix.
- **G3.** `release.yml` builds Darwin (`aarch64-apple-darwin` and `x86_64-apple-darwin`, standard and `gpu`) only on `push` (`master` when `release.yml` / `Cargo.toml` / `Cargo.lock` change, and `v*` tags) and `workflow_dispatch`, not on `pull_request`.
- **G4.** Fold `launcher scripts (macos-latest)` into `agent bridge (macos-latest)` while keeping the `/bin/bash 3.2` PATH test invariant on macOS and without breaking existing static CI contract tests (`test_launcher_scripts.py`, `test_endurance_harness.py`, `test_release_skew.py`, `crates/cli/tests/e2e_opaque_suite.rs`, `crates/master/src/lib.rs`).

## Non-goals

- Changing which Rust or Python tests run for code PRs on Linux, macOS, or Windows.
- Modifying `workspace-test` Step 7 / Step 8 Windows AppContainer deduplication.
- Altering scheduled weekly runs (`cron: "17 3 * * 1"`), Miri, or cargo-fuzz targets.

## Design

### D1. Fail-closed PR path classification (`scripts/ci_changes.py` and `changes` job)

A lightweight `changes` job (`name: detect changed paths`, `runs-on: ubuntu-latest`, `fetch-depth: 2`) executes `scripts/ci_changes.py` and writes `docs_only`, `os_all`, and `os_unix` outputs:

- On `pull_request`, `changed_files_from_pr_merge()` verifies `HEAD^2` exists and reads NUL-delimited file paths via `git diff -z --name-only HEAD^1 HEAD`.
- Missing `HEAD^2` (single-parent checkout), non-`pull_request` events (`push`, `workflow_dispatch`), git errors, an empty file list, path traversal segments (`.`, `..`, `\`, leading `/`), or any file outside (`*.md`, `docs/**`, `benchmarks/**/results/**`) fail closed to `docs_only=false`, `os_all=["ubuntu-latest", "macos-latest", "windows-latest"]`, and `os_unix=["ubuntu-latest", "macos-latest"]`.
- Only when `GITHUB_EVENT_NAME == "pull_request"` and all changed paths match the allowlist do `os_all` and `os_unix` shrink to `["ubuntu-latest"]`.
- `clippy`, `gpu-wgpu`, `test`, `workspace-test`, and `agent-bridge` read `needs.changes.outputs.os_all`; `sec5-hardened-runner` reads `needs.changes.outputs.os_unix`.

### D2. Darwin target gating in `.github/workflows/release.yml`

- `on.push` specifies `branches: [master]`, `tags: ['v*']`, and `paths: ['.github/workflows/release.yml', 'Cargo.toml', 'Cargo.lock']` so routine pushes to `master` do not spawn Release runs while tag pushes (for which GitHub Actions ignores `paths`) and manifest/workflow changes on `master` build all eight targets.
- A new `plan` job (`runs-on: ubuntu-latest`) emits a single-line JSON matrix `targets`: Linux + Windows (4 builds) on `pull_request`; Linux + Windows + `aarch64-apple-darwin` + `x86_64-apple-darwin` (8 builds) on `push`, tags, and `workflow_dispatch`.
- `concurrency.group` uses `${{ github.workflow }}-${{ github.event_name == 'pull_request' && github.ref || github.sha }}` so `master` / tag pushes never collide with branch refs.

### D3. Folding `launcher scripts (macos-latest)` into `agent bridge (macos-latest)`

- `launcher-scripts` drops its matrix and runs on `ubuntu-latest` only as `launcher scripts (ubuntu-latest)`.
- `agent-bridge` increases `timeout-minutes` from `10` to `20`, keeps `python tests/test_agent_bridge.py` and `test_ci_push_runs.py`, adds `python tests/test_ci_changes.py`, runs `tests/test_launcher_scripts.py` on macOS under `export PATH="/bin:$PATH"` (`shell: bash`) so `/bin/bash 3.2` is preserved, and runs `python tests/test_launcher_scripts.py` on Linux and Windows. This saves one full checkout + runner allocation per PR.

### D4. Branch protection migration (`ci required`)

A new `ci-required` job (`name: ci required`, `if: always() && github.event_name != 'schedule'`, `runs-on: ubuntu-latest`) depends on `changes`, `fmt`, `clippy`, `gpu-wgpu`, `test`, `workspace-test`, `sec5-hardened-runner`, `launcher-scripts`, `agent-bridge`, `audit`, and `deny`, and exits non-zero unless every upstream job result is `"success"`.

#### Before / After macOS (and Windows) job counts per PR run

| PR category | macOS before | macOS after | Windows before | Windows after |
|---|---:|---:|---:|---:|
| Docs-only PR (`*.md`, `docs/**`, `benchmarks/**/results/**`) | 7 | **0** (`-100%`) | 5 | **0** (`-100%`) |
| Standard code PR | 7 | **6** (`-14.3%`) | 5 | 5 |
| Manifest / release PR (`Cargo.toml`, `Cargo.lock`, `release.yml`) | 11 (`9` arm64 + `2` Intel) | **6** (`-45.5%`) | 7 | 7 |

#### Branch protection required checks on `master` (owner action before/on merge)

Before this PR merges cleanly onto `master`:
- **Remove at minimum:** `launcher scripts (macos-latest)` (this job name is replaced by the step inside `agent bridge (macos-latest)`).
- **Recommended full replacement:** replace all 21 per-job contexts below with the single aggregate check **`ci required`**:
  - Remove: `agent bridge (macos-latest)`, `agent bridge (ubuntu-latest)`, `agent bridge (windows-latest)`, `cargo audit`, `clippy (macos-latest)`, `clippy (ubuntu-latest)`, `clippy (windows-latest)`, `gpu-wgpu (macos-latest)`, `gpu-wgpu (ubuntu-latest)`, `gpu-wgpu (windows-latest)`, `launcher scripts (macos-latest)`, `launcher scripts (ubuntu-latest)`, `rustfmt`, `sec5 hardened runner (macos-latest)`, `sec5 hardened runner (ubuntu-latest)`, `unit tests (macos-latest)`, `unit tests (ubuntu-latest)`, `unit tests (windows-latest)`, `workspace tests (macos-latest)`, `workspace tests (ubuntu-latest)`, `workspace tests (windows-latest)`.
  - Add: **`ci required`**.
  - Wait until `ci required` replaces the 11 `(macos-latest)` / `(windows-latest)` per-OS contexts before relying on docs-only PRs skipping those runners.

## Compatibility

`scripts/ci_changes.py` uses Python 3 standard library only (`>= 3.8`, compatible with local Python 3.11 and CI Python 3.12). Workflow `uses:` references remain pinned to the exact existing 40-hex commit SHAs (`LV-5`). All existing static contract tests on `ci.yml` continue to pass unchanged.

## Security

No new third-party GitHub Actions, tokens, or network calls are added. `scripts/ci_changes.py` inspects only local `git` object metadata (`HEAD^1..HEAD`) created by `actions/checkout` and fails closed (`docs_only=false`) on any malformed path, missing parent, non-PR event, or git error. `release.yml` retains `pull_request` SHA256SUMS packaging without `id-token`/`contents` write permissions on untrusted fork PRs.

## Test plan

- `tests/test_ci_changes.py`: unit tests for `is_doc_path` / `is_docs_only` / `compute_outputs`, real temporary `git` merge-commit tests (`docs_only=true`, mixed `docs_only=false`, `push` fail-closed, single-parent fail-closed), and static contract assertions on `.github/workflows/ci.yml` and `.github/workflows/release.yml` including 40-hex `uses:` pinning.
- Existing suites: `tests/test_m1_challenger_hygiene.py`, `tests/test_launcher_scripts.py`, `tests/test_endurance_harness.py`, `tests/test_release_skew.py`, `cargo test --locked -p rusty_grid_master --lib test_every_non_rust_file_in_tests_is_named_by_a_runner`, and `cargo test --locked -p rusty_grid_cli --test e2e_opaque_suite` (`f2_t`, `f3_t`, `t3_f2_f3_m2`, `s5`).

## Work items

Note: `CI-1` closed in pull request 306 (design 0088), so the coordinator's 2026-12-03 `M1` ("CI-1") task is tracked under claimed item `CI-2`.

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| CI-2 | Cut macOS CI load: docs-only path filter, `release.yml` darwin PR gate, fold `launcher scripts (macos-latest)` into `agent bridge (macos-latest)`, aggregate `ci required` check | `.github/workflows/ci.yml`, `.github/workflows/release.yml`, `scripts/ci_changes.py`, `tests/test_ci_changes.py`, `docs/design/0116-cut-macos-ci-load.md`, `docs/README.md`, `CHANGELOG.md` | `test_ci_changes.py` and existing CI contract tests pass locally, PR CI passes, and branch protection switches to `ci required` | Implemented (PR 540) |

## Status log

- 2026-12-02: Drafted design 0116 and implemented `CI-2` (`agent-mac-ag`, `DAY_2026-12-03-queue.md` `M1`).
- 2026-12-05: Status sync on `master` (`0e3f581c`): `CI-2` merged in pull request 540 (`7e4c7eef`), branch
  protection switched to `ci required`, and `docs/guides/cut-a-release.md` aligned in pull request 557
  (`0e3f581c`).
