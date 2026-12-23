# Research campaigns (`APP-6`)

This directory holds the campaign sheets, manifests, run records, and submission driver for Stage 1 of [design 0094](../../docs/design/0094-road-to-a-shared-research-grid.md).

## Contents

| Path | What it is |
|---|---|
| [`driver.py`](driver.py) | Standard-library Python campaign driver over `oxideswarm submit --json --verify 1` (`APP-6` step 4) |
| [`2026-11-pilot/README.md`](2026-11-pilot/README.md) | Campaign sheet and one-page participant guide for the Stage 1 Anima Engine pilot (`APP-6` step 1) |
| [`2026-11-pilot/manifest.json`](2026-11-pilot/manifest.json) | Generated 200-unit sweep manifest (`4 x 5 x 10` grid at `450,000` ticks per arm) for the Anima Engine `run_esel1_experiment --trial` runner pinned at commit `963f436e` (Anima Engine pull request 167); per-system runner hashes are filled in before the dry run |
| [`2026-11-pilot/dry_run_manifest.json`](2026-11-pilot/dry_run_manifest.json) | 12-unit runnable dry-run manifest for `APP-6` step 2 on `0.4.4` |
| [`2026-11-pilot/standin_workload.py`](2026-11-pilot/standin_workload.py) | Deterministic Python stand-in workload writing `out/smoke/verify_checksums.txt` and `out/smoke/runs.csv` |

## Rules

1. Commit a campaign sheet and manifest before running the campaign ([design 0094](../../docs/design/0094-road-to-a-shared-research-grid.md) D1).
2. Keep records under `<campaign>/results/` free of personal names, host names, user names, worker names, worker UUIDs, IP addresses, secrets, and invite strings.
3. Verify the driver with `python3 tests/test_campaign_driver.py` (`unittest`, standard library only).

## Resuming campaigns (`--resume` and `--rerun-changed`)

- Every recorded unit carries a SHA-256 `fingerprint` of the resolved inputs that determine its result (`id`, `seed`, `params`, `command`, `args`, `env`, `inputs`, `outputs`, `verify`, `verify_file`, `verify_any_system`, `workload.commit`, `runner_system`, `runner_sha256`); run-shape flags (`--concurrency`, `--limit`, `--shard`, timeouts, master address, secret path) are excluded.
- The fingerprint covers the unit definition and the **paths** of input files (and of `verify_file`), **not the contents** of those files. If you change a file in place, `--resume` keeps the old results; use a new `campaign_id` and `--record` (or a new file name). The `--runner` binary is different: it is checked against the manifest's pinned `runner_sha256`.
- `--resume` (including `--dry-run`) recomputes each retained unit's fingerprint and stops with a non-zero exit code before submitting anything if any unit definition changed, naming the affected unit IDs and differing fields. Start a new campaign with a new `campaign_id` and `--record`, or pass `--rerun-changed` to drop changed units from the retained set and re-run them (recording the reason and previous fingerprint on each re-run unit).
- Pre-fingerprint records are checked partially against `seed`, `params`, and `workload.runner_sha256` with a one-line notice; units lacking both a fingerprint and comparable fields are refused.
