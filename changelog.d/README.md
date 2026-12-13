# Changelog Fragments (`changelog.d/`)

This directory holds per-PR changelog fragment files for `CHG-1` ([design 0117](../docs/design/0117-changelog-fragments.md)).

## Fragment format

1. Create one file named `<pr-or-item>.md` (lowercase ASCII `^[a-z0-9][a-z0-9._-]*\.md$`, e.g. `542-team2-leases.md` or `bug-45-pause-guard.md`).
2. Use UTF-8 without BOM and LF (`\n`) line endings only.
3. Add one or more `### <Section>` headings from the Keep a Changelog vocabulary:
   - `### Wire change (protocol <N>)`
   - `### Security`
   - `### Added`
   - `### Changed`
   - `### Deprecated`
   - `### Removed`
   - `### Fixed`
   - `### Tests and benchmarks`
   - `### Documentation`
4. Put one or more `- ` bullet items under each heading (no `## [X.Y.Z]` headers in fragments).

## Commands

Validate fragments locally (also checked by `tests/test_m1_challenger_hygiene.py`):

```bash
python3 scripts/assemble_changelog.py --check
```

Preview assembled sections or assemble for a release:

```bash
python3 scripts/assemble_changelog.py --preview
python3 scripts/assemble_changelog.py --version 0.4.8 --date 2026-12-03 --dry-run
python3 scripts/assemble_changelog.py --version 0.4.8 --date 2026-12-03 --apply
```
