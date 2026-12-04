# OpenSSF Best Practices & Supply-Chain Readiness Checklist (`LV-5`)

This guide tracks OxideSwarm's supply-chain verification state and maps each category of the **OpenSSF Best Practices Badge (Passing level)** (`https://www.bestpractices.dev/en/criteria/0`) to verified repository evidence so the project owner can complete `LV-5` step 6 ([design 0058](../design/0058-lasting-value.md), [BACKLOG.md](../BACKLOG.md)).

## Live Supply-Chain Audit (`2026-12-03`, `master` `7e4c7eef`)

| LV-5 Step | Control | Status on `master` | Verified Evidence |
|---|---|---|---|
| Step 1 | Dependency licence/source policy (`deny.toml` + `cargo deny`) | **Implemented & required** | `deny.toml` enforces ten explicitly listed OSI/permissive licences (plus `NCSA` scoped to `libfuzzer-sys` in `fuzz/`), `unknown-registry = "deny"`, `unknown-git = "deny"`, `crates.io` only. After `CI-2` (`#540`, `7e4c7eef`), the `deny` job is a mandatory upstream dependency of the required `ci required` branch-protection check (`.github/workflows/ci.yml`). |
| Step 2 | SLSA build provenance (`actions/attest`) | **Implemented** | `.github/workflows/release.yml` (`checksums` job) attests every release archive with `actions/attest` using job-scoped `id-token: write` and `attestations: write` (skipped on fork PRs; supports `workflow_dispatch` `mode=attest-only`). Verified on manual run `44284015567` (accepts untouched archive, rejects 1-byte tamper with HTTP 404). |
| Step 3 | Verification instructions for users | **Implemented** | `README.md` (`Install` section) documents `gh attestation verify <ARCHIVE> --repo DuongNAD/OxideSwarm`, stating what provenance proves (build origin and commit) and does not prove (source safety); [SECURITY.md](../SECURITY.md) links to it. |
| Step 4 | Pinned GitHub Actions + least-privilege tokens | **Implemented** | `61/61` workflow `uses:` directives across `.github/workflows/ci.yml`, `release.yml`, and `scorecard.yml` are pinned to full 40-hex commit SHAs with tag comments; top-level default is `permissions: contents: read`; `.github/dependabot.yml` covers `github-actions` and `cargo`. |
| Step 5 | OpenSSF Scorecard workflow & badge | **Implemented & running green** | `.github/workflows/scorecard.yml` runs on pushes to `master` and weekly, uploads SARIF to GitHub Code Scanning, and publishes results (`README.md` carries the badge). Consecutive green runs on `master` include `47049228471` (`5729826b`), `47043394844` (`9a3d890c`), `47040689617` (`a5a939f2`), and `47031563661` (`ca0021a1`). |
| Step 6a | `cargo deny` as a required check | **Enforced via `ci required`** | `CI-2` (`#540`, `7e4c7eef`) switched branch protection to `ci required`, which fails closed unless `deny` succeeds. |
| Step 6b | OpenSSF Best Practices questionnaire | **Owner action** | Submit at `https://www.bestpractices.dev` using the mapped answers below. |

## OpenSSF Best Practices (Passing Level) Evidence Map

| Category | Key Passing Criteria | OxideSwarm Evidence / Answer | Status |
|---|---|---|---|
| **Basics** | Project website/README describing purpose, OSI-approved licence(s), documentation, governance | [README.md](../../README.md), dual `MIT OR Apache-2.0` ([LICENSE-MIT](../../LICENSE-MIT), [LICENSE-APACHE](../../LICENSE-APACHE); GitHub SPDX `Apache-2.0`), [CITATION.cff](../../CITATION.cff), [GOVERNANCE.md](../../GOVERNANCE.md), [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md), [CONTRIBUTING.md](../../CONTRIBUTING.md), [docs/README.md](../README.md). | Ready |
| **Change Control** | Public version-controlled repo, unique semantic release versions, human-readable release notes including security fixes | Public Git repository (`DuongNAD/OxideSwarm`), SemVer git tags (`v0.4.x`), [CHANGELOG.md](../../CHANGELOG.md) in Keep a Changelog format naming CVE/RUSTSEC updates (`RUSTSEC-2026-0620`, `RUSTSEC-2026-0626`), release runbook in [cut-a-release.md](cut-a-release.md). | Ready |
| **Reporting** | Bug-reporting process, private vulnerability reporting process, target response time `<= 14` days | GitHub Issues for non-security bugs; GitHub Private Vulnerability Reporting (`https://github.com/DuongNAD/OxideSwarm/security/advisories/new`) documented in [SECURITY.md](../SECURITY.md) section 9 with a `<= 14`-day initial response target. | Ready |
| **Quality** | Working build system, automated test suite in CI covering major functionality, new-feature test policy, compiler warnings treated as errors | Cargo workspace (`cargo build --locked`, `cargo test --locked`), CI matrix across Linux/macOS/Windows gated by `ci required` (`.github/workflows/ci.yml`), `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`, `docs/reference.md` and link hygiene (`tests/test_m1_challenger_hygiene.py`). | Ready |
| **Security** | Publicly reviewed cryptography, authenticated encryption, secure defaults, no leaked credentials, signed/attested release provenance, secure delivery over HTTPS | Standard RustCrypto / `ring` / `snow` (Noise IK) / `iroh` (QUIC/TLS) primitives; authenticated encrypted wire records; loopback-only default binds (`127.0.0.1`); mode `0600` / protected Windows DACLs on secrets; `actions/attest` provenance + `SHA256SUMS` over HTTPS ([SECURITY.md](../SECURITY.md)). | Ready |
| **Analysis** | Static analysis in CI, dynamic / memory-safety analysis, dependency vulnerability & licence scanning | Static: `clippy -D warnings`, `deny_undocumented_unsafe` (`LV-4`). Dynamic/UB: `cargo fuzz` (7 fuzz targets in [fuzz/README.md](../../fuzz/README.md)) and `cargo miri` (`rusty_grid_core`, `.github/workflows/ci.yml`). Dependencies: `cargo audit` (`.cargo/audit.toml`) + `cargo deny` (`deny.toml`) + Dependabot + OpenSSF Scorecard. | Ready |

## Owner Steps to Close `LV-5`

1. Sign in at `https://www.bestpractices.dev` with the repository owner account and register `https://github.com/DuongNAD/OxideSwarm`.
2. Fill out the Passing-level questionnaire using the evidence links in the table above (all required Passing items are backed by files on `master`).
3. Add the resulting OpenSSF Best Practices badge link to `README.md` (beside the OpenSSF Scorecard badge) and mark `LV-5` `Implemented` in [docs/BACKLOG.md](../BACKLOG.md).
