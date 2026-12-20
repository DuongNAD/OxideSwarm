# OpenSSF Best Practices & Supply-Chain Readiness Checklist (`LV-5`, `LAUNCH-8`)

This guide tracks OxideSwarm's supply-chain verification state, its live **OpenSSF Scorecard** breakdown, and the exact answers for the **OpenSSF Best Practices Badge (Passing level)** (`https://www.bestpractices.dev/en/criteria/0`) so the project owner can register the repository and close `LV-5` step 6 ([design 0058](../design/0058-lasting-value.md), [BACKLOG.md](../BACKLOG.md)).

## Live Supply-Chain & Scorecard Audit (`2026-12-20`, `master @ 5b86c6de`)

Live Scorecard API result (`api.scorecard.dev/projects/github.com/DuongNAD/OxideSwarm`, run `2026-12-20T03:07:34Z` on `5b86c6de`, Scorecard `v5.7.0`): **overall `7.1 / 10`** (up from `6.1 / 10` on `2026-12-15`).

| Check | Score | Verified Status / Action |
|---|---:|---|
| `CI-Tests` | `10` | `30/30` merged PRs checked by CI (`ci required` gates merge). |
| `Dependency-Update-Tool` | `10` | `.github/dependabot.yml` covers `cargo` and `github-actions`. |
| `Dangerous-Workflow` | `10` | No dangerous GitHub Actions patterns detected. |
| `Fuzzing` | `10` | 13 `cargo fuzz` targets under `fuzz/fuzz_targets/` ([fuzz/README.md](../../fuzz/README.md)). |
| `License` | `10` | Dual `MIT OR Apache-2.0` (`LICENSE-MIT`, `LICENSE-APACHE`). |
| `Maintained` | `10` | `30` commits in the last 90 days (repository passed the 90-day age threshold). |
| `Security-Policy` | `10` | Root [SECURITY.md](../../SECURITY.md) (merged in `#736` `LAUNCH-5`) and [docs/SECURITY.md](../SECURITY.md). |
| `Token-Permissions` | `10` | Top-level `permissions: contents: read`; minimal job-scoped tokens. |
| `Binary-Artifacts` | `9` | 1 checked-in binary: `packaging/android/app/gradle/wrapper/gradle-wrapper.jar` (parked `AND-1`). |
| `Pinned-Dependencies` | `9` | `62/62` GitHub Actions `uses:` directives (`33/33` GitHub-owned + `29/29` third-party) pinned to 40-hex SHAs. Only 1 non-info warning: `packaging/agent_mesh/android/run_agent_node_termux.sh:64` (`pip install websockets` without hash pin). |
| `Vulnerabilities` | `6` | 4 OSV advisories: 3 unmaintained-crate warnings (`RUSTSEC-2025-0141` `bincode`, `RUSTSEC-2026-0543` `chrono`, `RUSTSEC-2024-0436` `paste` in `fuzz/Cargo.lock`) and 1 nightly-only AVX-512 advisory (`RUSTSEC-2026-0620` `curve25519-dalek 4.1.3` transitive via `snow`/`spake2`, documented in `.cargo/audit.toml`; `5.x` already bumped to `5.1.0`). |
| `Signed-Releases` | `3` | `2/5` recent releases carry signed `SHA256SUMS.sig` (`v0.4.10` and `v0.4.11`). Climbs naturally as `v0.5.0` and later releases ship signed `SHA256SUMS.sig` + SLSA provenance (old `v0.4.7`–`v0.4.9` tags are left immutable). |
| `CII-Best-Practices` | `0` | **Quick win (owner action):** register `DuongNAD/OxideSwarm` at `https://www.bestpractices.dev` using the Passing evidence map below. |
| `SAST` | `0` | **Quick win (`[C]` proposal):** `cargo clippy -D warnings` runs on every PR, but Scorecard `SAST` looks for CodeQL / SonarCloud / Qodana / Semgrep check runs. Proposed standalone `.github/workflows/codeql.yml` using `github/codeql-action/{init,analyze}` with `languages: [rust, actions, python]` and `build-mode: none` (`rust-analyzer`, no full Cargo build; typically `< 10 min` in parallel, zero added latency to `ci required`). |
| `Code-Review` | `0` | **No gaming:** solo-maintainer repository (`0/27` approved changesets; `DuongNAD` cannot self-approve PRs on GitHub, and AI coding agent reviews are posted as PR comments rather than fake accounts). Improves naturally when a second human maintainer joins ([GOVERNANCE.md](../../GOVERNANCE.md)). |
| `Contributors` | `0` | **No gaming:** single-author project (`0` outside companies/organizations so far). Improves organically as external contributors land commits. |
| `Branch-Protection` | `-1` | Classic branch protection is unreadable by the default `GITHUB_TOKEN` (documented `scorecard-action` limitation). |
| `Packaging` | `-1` | No GitHub/GitLab package publishing workflow detected yet (`ECO-5`, Planned). |

## `LV-5` Control Verification (`2026-12-20`)

| LV-5 Step | Control | Status on `master` | Verified Evidence |
|---|---|---|---|
| Step 1 | Dependency licence/source policy (`deny.toml` + `cargo deny`) | **Implemented & required** | `deny.toml` enforces ten OSI/permissive licences (`NCSA` scoped to `libfuzzer-sys` in `fuzz/`), `unknown-registry = "deny"`, `unknown-git = "deny"`, `crates.io` only. `deny` is a required upstream job of `ci required` (`.github/workflows/ci.yml`). |
| Step 2 | SLSA build provenance (`actions/attest`) + offline Ed25519 `SHA256SUMS.sig` | **Implemented** | `.github/workflows/release.yml` attests all 8 archives with `actions/attest` (verified `8/8` live on `v0.4.11` run `49530176493`, `2026-12-15`); offline Ed25519 signing of `SHA256SUMS` pinned to `pubkey_fp=8e96465eced8` (`crates/cli/src/update/verify.rs`). |
| Step 3 | Verification instructions for users | **Implemented** | `README.md` (`Install`), root [SECURITY.md](../../SECURITY.md), and [docs/SECURITY.md](../SECURITY.md) document `SHA256SUMS` and `gh attestation verify <ARCHIVE> --repo DuongNAD/OxideSwarm`. |
| Step 4 | Pinned GitHub Actions + least-privilege tokens | **Implemented** | Every workflow `uses:` directive (`62/62`) in `.github/workflows/{ci,release,scorecard}.yml` is pinned to a 40-hex commit SHA; top-level `permissions: contents: read`; `.github/dependabot.yml` enabled. |
| Step 5 | OpenSSF Scorecard workflow & API publishing | **Implemented & green** | `.github/workflows/scorecard.yml` runs on pushes to `master` and weekly (`scorecard-action v2.6.0` on `5b86c6de`, run `50573745013` GREEN, live API score `7.1 / 10`). |
| Step 6a | `cargo deny` as a required check | **Enforced via `ci required`** | Branch protection requires `ci required`, which fails closed unless `deny` succeeds. |
| Step 6b | OpenSSF Best Practices questionnaire | **Owner action** | Submit at `https://www.bestpractices.dev` using the mapped answers below. |

## OpenSSF Best Practices (Passing Level) Evidence Map

| Category | Key Passing Criteria | OxideSwarm Evidence / Answer to Submit | Status |
|---|---|---|---|
| **Basics** | Project website/README describing purpose, OSI-approved licence(s), documentation, governance | [README.md](../../README.md), dual `MIT OR Apache-2.0` ([LICENSE-MIT](../../LICENSE-MIT), [LICENSE-APACHE](../../LICENSE-APACHE)), [CITATION.cff](../../CITATION.cff), [GOVERNANCE.md](../../GOVERNANCE.md), [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md), [CONTRIBUTING.md](../../CONTRIBUTING.md), [docs/README.md](../README.md). | Ready |
| **Change Control** | Public version-controlled repo, unique SemVer tags, human-readable release notes naming security fixes | Public Git repo (`DuongNAD/OxideSwarm`), SemVer tags (`v0.4.x`), [CHANGELOG.md](../../CHANGELOG.md) (Keep a Changelog format naming `RUSTSEC-2026-0620`, `RUSTSEC-2026-0626`), [cut-a-release.md](cut-a-release.md). | Ready |
| **Reporting** | Bug-reporting process, private vulnerability reporting process, target response time `<= 14` days | GitHub Issues (`.github/ISSUE_TEMPLATE/`) for bugs; GitHub Private Vulnerability Reporting is enabled (`enabled: true`, verified via live API `repos/DuongNAD/OxideSwarm/private-vulnerability-reporting` on `2026-12-20`) and documented in root [SECURITY.md](../../SECURITY.md) and [docs/SECURITY.md](../SECURITY.md#9-reporting-a-problem) with a `<= 14`-day initial acknowledgement target. | Ready |
| **Quality** | Working build system, automated CI test suite, new-feature test policy, compiler warnings as errors | Cargo workspace (`cargo build --locked`, `cargo test --locked`), Linux/macOS/Windows CI matrix gated by `ci required`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`, link hygiene (`tests/test_m1_challenger_hygiene.py`), and `docs/reference.md` update policy (`CONTRIBUTING.md`). | Ready |
| **Security** | Standard reviewed cryptography, authenticated encryption, secure defaults, no leaked credentials, attested/signed release delivery over HTTPS | Standard `ring` / RustCrypto / `snow` (Noise IK) / `iroh` (QUIC/TLS) primitives; ChaCha20-Poly1305 encrypted wire records (`0x04`); loopback-only default binds (`127.0.0.1`); mode `0600` / owner-only Windows DACLs on secrets; GitHub Secret Scanning + Push Protection enabled (`2026-12-15` live API verified); `actions/attest` SLSA provenance + Ed25519-signed `SHA256SUMS.sig` over HTTPS. | Ready |
| **Analysis** | Static analysis in CI, dynamic / memory-safety analysis, dependency vulnerability & licence scanning | Static: `cargo clippy --workspace --all-targets -- -D warnings`, `deny_undocumented_unsafe` (`LV-4`), plus proposed CodeQL Rust (`build-mode: none`) workflow. Dynamic/UB: `cargo fuzz` (13 targets in [fuzz/README.md](../../fuzz/README.md)) and `cargo miri` (`rusty_grid_core`). Dependencies: `cargo audit`, `cargo deny`, Dependabot, and OpenSSF Scorecard. | Ready |

## Owner Steps to Close `LV-5` & `LAUNCH-8`

1. *(Done `2026-12-18`, verified `2026-12-20`)* GitHub Private Vulnerability Reporting is enabled (`enabled: true` via live API).
2. Sign in at `https://www.bestpractices.dev` with the repository owner account and register `https://github.com/DuongNAD/OxideSwarm`.
3. Fill out the Passing-level questionnaire using the **Evidence Map** above (all 6 required Passing categories are Ready and backed by files on `master`).
4. Add the resulting OpenSSF Best Practices badge link to `README.md` and mark `LV-5` `Implemented` in [docs/BACKLOG.md](../BACKLOG.md).
5. *(Optional `[C]` PR)* Approve adding a standalone `.github/workflows/codeql.yml` (`build-mode: none` for `rust`, plus `actions` and `python`) to raise OpenSSF Scorecard `SAST` from `0` to `10` without slowing `ci required`.
