# 0117: Changelog fragments under `changelog.d/` and release-time assembler

Status: Draft
Created: 2026-12-02    Updated: 2026-12-02

## Summary

Replace direct per-PR edits to `## [Unreleased]` inside `CHANGELOG.md` with per-PR fragment files under `changelog.d/<pr-or-item>.md`, assembled deterministically into `CHANGELOG.md` when preparing a release (`CHG-1`). This Draft proposal adds the specification, `scripts/assemble_changelog.py`, fragment validation tests, and the hygiene check hook without changing `.github/workflows/*`, `CLAUDE.md`, or active PR conventions until the coordinator accepts it.

## Context

`CHANGELOG.md` follows Keep a Changelog with every pull request inserting lines under `## [Unreleased]`. On `2026-12-02`, after `#533` merged into `origin/master`, nearly every open pull request (`#475`, `#520`, `#526`, `#534`, `#379`, `#384`, `#528`–`#531`, `#537`) immediately hit `CHANGELOG.md` merge conflicts or auto-merged entries below `## [0.4.7]`, forcing repeated conflict pushes and CI re-runs on scarce `macos-latest` runners. Moving PR entries into disjoint files under `changelog.d/` removes every cross-PR merge conflict on `CHANGELOG.md` and preserves the release-time `[0.4.7]`/`[0.4.6]` boundary cleanly.

## Goals

- **G1.** Eliminate `CHANGELOG.md` merge conflicts between concurrent pull requests by giving each PR its own file under `changelog.d/<pr-or-item>.md`.
- **G2.** Preserve the exact Keep a Changelog section order (`Wire change`, `Security`, `Added`, `Changed`, `Deprecated`, `Removed`, `Fixed`, `Tests and benchmarks`, `Documentation`) and keep existing release sections (`## [0.4.7]` and earlier) untouched byte-for-byte.
- **G3.** Enforce fragment validity (UTF-8 without BOM, LF endings, allowed section headings, bullet syntax, no nested directories or symlinks) locally via `tests/test_m1_challenger_hygiene.py`.
- **G4.** Use standard-library Python only (`scripts/assemble_changelog.py`) with explicit `--dry-run` vs `--apply` modes.

## Non-goals

- Backfilling fragments for already-released versions (`0.4.7` and older) or deleting `CHANGELOG.md`.
- Changing `.github/workflows/*`, branch protection rules, or `CLAUDE.md` in this Draft proposal PR (`V4` scope; deferred until coordinator acceptance).

## Design

### D1. Fragment layout and naming (`changelog.d/`)

Each PR adds one regular file `changelog.d/<pr-or-item>.md` (lowercase ASCII matching `^[a-z0-9][a-z0-9._-]*\.md$`, excluding `README.md` and `.gitkeep`). Subdirectories and symlinks are rejected. Each fragment contains one or more `### <Section>` headings from the allowed set (`Wire change (protocol <N>)`, `Security`, `Added`, `Changed`, `Deprecated`, `Removed`, `Fixed`, `Tests and benchmarks`, `Documentation`) followed by `- ` bullet lines (with two-space continuation lines allowed). Release-level `## [...]` headers are forbidden inside fragments.

### D2. Deterministic assembler and hygiene integration (`scripts/assemble_changelog.py`)

`scripts/assemble_changelog.py` supports:

- `--check`: validates every fragment in `changelog.d/` (zero exit when empty or valid; exits `1` with `file:line` error on invalid format, BOM, CRLF, or disallowed entries). Wired into `tests/test_m1_challenger_hygiene.py` (`test_changelog_fragments_valid`).
- `--preview`: prints combined fragment sections to stdout without modifying files.
- `--version <X.Y.Z> --date <YYYY-MM-DD> (--dry-run | --apply) [--keep-fragments]`: merges any existing `## [Unreleased]` entries and all `changelog.d/*.md` fragments into a new `## [<X.Y.Z>] - <YYYY-MM-DD>` block directly beneath an empty `## [Unreleased]`, leaving all prior releases byte-for-byte unchanged and removing consumed fragments on `--apply` (preserving `changelog.d/README.md`).
- `--unreleased (--dry-run | --apply)`: folds fragments into `## [Unreleased]` when consolidating mid-cycle.

### D3. Open questions for coordinator decision

1. **Transition rule:** Once accepted, should PRs be forbidden from touching `CHANGELOG.md` directly (checked by `scripts/assemble_changelog.py --check` or CI), or permitted to use either `changelog.d/` or `CHANGELOG.md` during a short transition?
2. **Assembler timing:** Should `scripts/assemble_changelog.py --version <X.Y.Z> --date <YYYY-MM-DD> --apply` run solely in the release preparation PR (e.g. `cut-a-release.md`), keeping `changelog.d/*.md` intact until release cut, or also intermittently with `--unreleased`?
3. **CI enforcement:** Once accepted and documented in `CLAUDE.md` and [guides/cut-a-release.md](../guides/cut-a-release.md), should `tests/test_m1_challenger_hygiene.py` stay the sole gate (no workflow YAML changes needed), since CI already runs it in `agent-bridge` and `f2_t1_python_hygiene_suite_passes`?

## Compatibility

- **Wire format & store:** Documentation and release tooling only; zero changes to Rust crates, wire protocol, or `TaskStore`.
- **Existing `CHANGELOG.md`:** Existing `## [Unreleased]` content merges ahead of fragments smoothly during transition.

## Security

- Rejects symlinks, subdirectories, non-matching filenames (`..`, uppercase/spaces), UTF-8 BOM, and CR/CRLF bytes inside `changelog.d/`.
- Uses stdlib Python only; zero network calls, zero subprocesses in the assembler itself.

## Test plan

- `python scripts/assemble_changelog.py --check` (0 fragments in repo cleanly accepted)
- `python tests/test_m1_challenger_hygiene.py` (`12/12` including `test_changelog_fragments_valid` and `ChangelogFragmentAssemblerTests` covering parsing, error diagnostics, deterministic ordering, `--dry-run`, `--apply` fragment cleanup, `--unreleased`, and preservation of `[0.4.7]` and older entries)
- `cargo test --locked -j 2 -p rusty_grid_master --lib test_every_non_rust_file_in_tests_is_named_by_a_runner` (`1/1`)
- `cargo test --locked -j 2 -p rusty_grid_cli --test e2e_opaque_suite f2_t` (`11/11` including `f2_t1_python_hygiene_suite_passes`)

## Work items

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| CHG-1 | Changelog fragments under `changelog.d/`, assembler script, hygiene check, and unit tests | `docs/design/0117-changelog-fragments.md`, `changelog.d/README.md`, `scripts/assemble_changelog.py`, `tests/test_m1_challenger_hygiene.py` | Unit tests + hygiene + `manifest_tests` + `f2_t` pass cleanly in this Draft PR | Partial (Draft proposal) |
| CHG-2 | Update `CLAUDE.md`, `docs/guides/cut-a-release.md`, and optional CI transition check | `CLAUDE.md`, `docs/guides/cut-a-release.md` | Coordinator approves D3 open questions and follow-up PR updates agent/release docs | Planned |

## Status log

- 2026-12-02: Draft design record, `changelog.d/README.md`, `scripts/assemble_changelog.py`, `tests/test_changelog_fragments.py`, and `test_changelog_fragments_valid` hygiene hook created for `CHG-1` (`win2/chg-1-changelog-fragments`).
- 2026-12-03: Folded `tests/test_changelog_fragments.py` into `ChangelogFragmentAssemblerTests` inside `tests/test_m1_challenger_hygiene.py` and removed the standalone `tests/` script so `manifest_tests::test_every_non_rust_file_in_tests_is_named_by_a_runner` passes without altering `.github/workflows/ci.yml`.
