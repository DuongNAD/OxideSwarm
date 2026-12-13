# Run Python tests in shards on the grid

## Goal

Fan a Python test suite (`pytest` or standard-library `unittest`) across multiple workers with `oxideswarm shard`, route tasks to machines that advertise `tool:python` and `--tag pytest` under `--isolation fs`, collect a single merged JUnit XML report with `--junit-out`, and stop early on failures with `--fail-fast`.

For running a single Python data-processing script on one named machine, see [python-script-on-a-chosen-machine.md](python-script-on-a-chosen-machine.md).

## Prerequisites

- **Every target worker must already have Python (and `pytest`, for the sharded `pytest` steps) installed by its owner.** OxideSwarm stages your test files via `--input` and never downloads interpreters or packages at runtime.
  - `HOST_PROBED_TOOLS` (`crates/core/src/capabilities.rs`) probes `python` automatically (skipping WindowsApps Microsoft Store aliases and macOS Command Line Tools stubs) and advertises `tool:python`, so `--require-tool python` selects Python-capable workers without a manual tag.
  - `pytest` is not probed automatically, so workers with `pytest` installed advertise `--tag pytest` and you select them with `--require-tag pytest`.
- An OxideSwarm `0.4.7` or later master and one or more workers authenticated with `--secret-file` (see [two-machine-cluster.md](two-machine-cluster.md) and [reference.md](../reference.md#command-line-reference); never use `--insecure`).
- **Isolation note (`--isolation fs`):**
  - On **Windows AppContainer** (`crates/worker/src/isolation/windows/toolchain.rs`), `C:\Program Files` and `C:\Windows\System32` are readable by default. A per-user Python install (such as `C:\Users\<USER>\AppData\Local\Programs\Python\Python313`) lives inside the user profile, so start the worker with `--isolation-read-dir <PYTHON_DIR>` pointing to the Python installation directory ([design 0074](../design/0074-external-runtime-allowlist-and-gpu-workloads.md)). Pass `-p no:cacheprovider --basetemp=.pytest_tmp` and `--env PYTHONDONTWRITEBYTECODE=1` so `pytest` writes only inside the task sandbox.
  - On **macOS Seatbelt** (`crates/worker/src/isolation/macos.rs`), `/usr/bin`, `/opt/homebrew`, and `/usr/local` are readable by default; if Python or a virtual environment lives under `$HOME`, pass `--isolation-read-dir <VENV_OR_PYTHON_DIR>`.
  - On **Linux Landlock** (`crates/worker/src/isolation/linux.rs`), `/usr` and `/opt` are readable by default; if Python or a virtual environment lives under `$HOME`, pass `--isolation-read-dir <VENV_OR_PYTHON_DIR>`.
- To practice on one Windows machine, set `<MASTER_IP>` to `127.0.0.1`, start the master with `--listen 127.0.0.1:18488 --discovery-port 0 --state-dir <STATE_DIR> --secret-file <SECRET>`, and start two workers with `--no-portal`, distinct `--name`, distinct `OXIDESWARM_HOME`, and dedicated `--sandbox-base-dir` paths inside a private temp or `.oxideswarm\sandboxes` directory.

## Steps

### 1. Start workers with `--isolation fs` and `--tag pytest`

Start each worker that has Python and `pytest` installed. On Windows, if Python is installed per-user (check with `python -c "import os, sys; print(os.path.dirname(sys.executable))"`), pass `--isolation-read-dir` pointing to that folder and set `RUSTY_GRID_ACL_GRANT_LOG` so you can revoke the capability ACEs cleanly later with `windows\revoke-isolation-acls.ps1`.

On the first Windows worker machine (`py-w1`, PowerShell):

```powershell
$pyDir = python -c "import os, sys; print(os.path.dirname(sys.executable))"
oxideswarm worker `
  --master <MASTER_IP>:8088 `
  --name py-w1 `
  --tag pytest `
  --isolation fs `
  --isolation-read-dir $pyDir `
  --max-concurrency 2 `
  --secret-file "$HOME\.oxideswarm\cluster.secret"
```

On a second worker machine (`py-w2`; add `--no-portal` and a separate `--sandbox-base-dir` if both workers share one host, PowerShell):

```powershell
$pyDir = python -c "import os, sys; print(os.path.dirname(sys.executable))"
oxideswarm worker `
  --master <MASTER_IP>:8088 `
  --name py-w2 `
  --tag pytest `
  --isolation fs `
  --isolation-read-dir $pyDir `
  --max-concurrency 2 `
  --no-portal `
  --secret-file "$HOME\.oxideswarm\cluster.secret"
```

Confirm that both workers advertise `tool:python`, `pytest`, `iso:fs`, and `state:connected` ([reference.md](../reference.md#oxideswarm-worker-flags)).

On the client machine (PowerShell or bash):

```bash
oxideswarm workers \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --json
```

### 2. Add a small shard dispatcher script to your Python project

`oxideswarm shard --count <N>` injects `OX_SHARD_INDEX` (`1..=N`) and `OX_SHARD_TOTAL` (`N`) into each shard ([sharded-runs.md](sharded-runs.md), `crates/cli/src/shard.rs`). Add a tiny standard-library dispatcher `scripts/run_shard.py` that sorts `tests/test_*.py`, runs this shard's slice with `pytest`, disables `.pytest_cache` writes outside the sandbox, and emits `junit.xml`:

```python
"""Run one OX_SHARD_INDEX / OX_SHARD_TOTAL slice of tests/ with pytest."""
import glob
import os
import sys
import pytest


def main() -> int:
    idx = int(os.environ.get("OX_SHARD_INDEX", "1"))
    total = int(os.environ.get("OX_SHARD_TOTAL", "1"))
    files = sorted(glob.glob(os.path.join("tests", "test_*.py")))
    mine = [f for i, f in enumerate(files) if (i % total) + 1 == idx]
    if not mine:
        print(f"shard {idx}/{total}: no test files assigned")
        return 0
    print(f"shard {idx}/{total}: running {mine}")
    sys.path.insert(0, os.getcwd())
    return pytest.main([
        "-q",
        "-p", "no:cacheprovider",
        "--basetemp=.pytest_tmp",
        "--junitxml=junit.xml",
        *mine,
    ])


if __name__ == "__main__":
    raise SystemExit(main())
```

### 3. Run the `pytest` suite across two shards and merge JUnit XML

Stage the project directory with `--input ./pyproj:.`, harvest each shard's `junit.xml`, and let `oxideswarm shard --junit-out` merge all shard reports into one JUnit XML file on the client. Passing `--env PYTHONDONTWRITEBYTECODE=1` keeps `__pycache__` writes out of the sandbox.

On the client machine (PowerShell):

```powershell
oxideswarm shard `
  --master <MASTER_IP>:8088 `
  --secret-file "$HOME\.oxideswarm\cluster.secret" `
  --count 2 `
  --require-tool python `
  --require-tag pytest `
  --require-isolation fs `
  --timeout-secs 60 `
  --input .\pyproj:. `
  --output junit.xml `
  --output-dir .\out-pytest `
  --junit-out .\out-pytest\merged-junit.xml `
  --env PYTHONDONTWRITEBYTECODE=1 `
  -- python scripts/run_shard.py
```

Re-running the same command without modifying project files reuses every content-addressed blob already cached on the master (`sent 0 of 8 blobs (0 B), 8 already on the master`).

### 4. Standard-library `unittest` fallback (no `pytest` installed)

If a worker advertises `tool:python` but does not have `pytest` installed, run `python -m unittest discover` directly with `oxideswarm submit --wait` (or replace `pytest.main(...)` in `scripts/run_shard.py` with `unittest.TestLoader().loadTestsFromName(...)` per shard file):

On the client machine (PowerShell):

```powershell
oxideswarm submit `
  --master <MASTER_IP>:8088 `
  --secret-file "$HOME\.oxideswarm\cluster.secret" `
  --require-tool python `
  --require-isolation fs `
  --timeout-secs 60 `
  --wait `
  --input .\pyproj:. `
  --env PYTHONDONTWRITEBYTECODE=1 `
  -- python -m unittest discover -s tests -v
```

### 5. Stop early on regressions with `--fail-fast`

Add `--fail-fast` to `oxideswarm shard` so a failing shard causes the client to cancel any still-running sibling shards, exit non-zero (`1`), and still write the merged JUnit XML containing the failure trace:

On the client machine (PowerShell):

```powershell
oxideswarm shard `
  --master <MASTER_IP>:8088 `
  --secret-file "$HOME\.oxideswarm\cluster.secret" `
  --count 2 `
  --fail-fast `
  --require-tool python `
  --require-tag pytest `
  --require-isolation fs `
  --timeout-secs 60 `
  --input .\pyproj:. `
  --output junit.xml `
  --output-dir .\out-fail `
  --junit-out .\out-fail\merged-junit.xml `
  --env PYTHONDONTWRITEBYTECODE=1 `
  -- python scripts/run_shard.py
```

## Verify

Inspect the merged JUnit XML produced in Step 3 using Python's standard library to confirm that all test cases ran across both shards with zero failures or errors.

On the client machine (PowerShell or bash):

```bash
python -c "import xml.etree.ElementTree as ET; r = ET.parse('out-pytest/merged-junit.xml').getroot(); print(r.tag, r.attrib)"
```

Expected output (all 8 tests across 4 files merged into one `<testsuites>` element):

```text
testsuites {'name': 'oxideswarm-shard', 'tests': '8', 'failures': '0', 'errors': '0', 'skipped': '0', 'time': '0.043000'}
```

When you are finished testing `--isolation-read-dir` on Windows, stop the workers and revoke the temporary capability ACEs:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\windows\revoke-isolation-acls.ps1
```

### Recorded run

Run on `2026-12-04` between `22:31:23` and `22:33:18 UTC` on Windows 11 `x86_64` using an isolated loopback cluster (`127.0.0.1:18488`, dashboard `127.0.0.1:18480`, `--discovery-port 0`, `--state-dir`, `--secret-file`, separate private `OXIDESWARM_HOME` and `RUSTY_GRID_ACL_GRANT_LOG` per worker, no `--insecure`; ACLs revoked via `windows\revoke-isolation-acls.ps1 -ManifestPath` with exit `0` after stopping both workers):

| Field | Value |
|---|---|
| Host hardware and OS | Windows 11 `x86_64` laptop (12 CPU cores, 16 GB RAM) |
| Release / binary | `rusty-grid 0.4.7` (built from `origin/master` `688ecfeb`) |
| Python tools | `Python 3.13.3` and `pytest 9.0.3` (per-user install, passed via `--isolation-read-dir`) |
| Workers | `py-w1` and `py-w2` (`--tag pytest --isolation fs --isolation-read-dir <PYTHON_DIR> --max-concurrency 2 --no-portal`, staggered start; both advertised `tool:python`, `pytest`, `iso:fs`, `slots:2`, `state:connected`) |
| Test inputs | 7 files (`2.7 KiB`: `src/__init__.py`, `src/stats.py`, `scripts/run_shard.py`, and 4 test modules `tests/test_{mean,median,variance,normalize}.py` with 8 tests total); Scenario 4 added `tests/test_fail_demo.py` (8 files, `2.9 KiB`, 9 tests) |

| Scenario | Command focus | Client exit | Wall clock (`Waited`) | Worker task times (`Sum`) | Blob transfer & merged JUnit result |
|---|---|---|---|---|---|
| 1. Cold `pytest` shard (`--count 2`) | `--require-tool python --require-tag pytest --require-isolation fs --junit-out` | `0` | `21.091 s` (`21.067 s`) | `py-w2` `20,797 ms` (`pytest` `0.17 s`) + `py-w1` `20,801 ms` (`pytest` `0.17 s`) = `41.598 s` (`2` machines) | `sent 8 of 8 blobs (3.2 KiB), 0 already on the master`; merged JUnit `8 tests, 0 failures, 0 errors, 0 skipped (0.043s)` |
| 2. Warm `pytest` shard (`--count 2`) | Exact re-run on warm master blob cache | `0` | `21.435 s` (`21.404 s`) | `py-w2` `21,329 ms` (`pytest` `0.16 s`) + `py-w1` `21,325 ms` (`pytest` `0.16 s`) = `42.654 s` (`2` machines) | `sent 0 of 8 blobs (0 B), 8 already on the master`; merged JUnit `8 tests, 0 failures, 0 errors, 0 skipped (0.043s)` |
| 3. Stdlib `unittest` fallback (`submit`) | `--require-tool python --require-isolation fs -- python -m unittest discover -s tests -v` | `0` | `14.062 s` (`14.034 s`) | `py-w1` `13,997 ms` (`unittest` `0.000 s`) | `sent 0 of 8 blobs (0 B), 8 already on the master`; `Ran 8 tests in 0.000s — OK` |
| 4. Failing shard (`--fail-fast`) | Added `tests/test_fail_demo.py` (`AssertionError: 15.0 != 999`) | `1` | `19.405 s` (`19.377 s`) | `py-w2` `19,262 ms` (exit `1`, `1 failed, 4 passed in 0.27s`) + `py-w1` `19,153 ms` (exit `0`, `4 passed in 0.16s`) = `38.415 s` | `sent 2 of 9 blobs (749 B), 7 already on the master`; merged JUnit `9 tests, 1 failures, 0 errors, 0 skipped (0.153s)` |

**Windows AppContainer overhead note:** On Windows `--isolation fs`, each task creates and tears down an AppContainer profile and applies read-only capability ACLs across `--isolation-read-dir` (`~14–20 s` per task for a full Python 3.13 installation tree, whereas `pytest` itself ran in `0.17 s`). Even on this tiny suite, two workers cut wall time in half relative to sum of task times (`21.067 s` waited vs `41.598 s` sum); sharding pays off most on Windows when each shard runs tens of seconds or minutes of real tests, or on macOS/Linux workers where Seatbelt/Landlock startup is sub-second.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| Worker does not advertise `tool:python` on Windows | Only the Microsoft Store alias (`WindowsApps\python.exe`) is on `PATH`, which `HOST_PROBED_TOOLS` skips intentionally (`TOOL-1`) | Install real Python (from python.org or the Windows USB `--toolset` kit), ensure its directory precedes `WindowsApps` on `PATH`, and restart the worker. |
| Python task fails with `Access is denied` or missing stdlib modules under Windows `--isolation fs` | Per-user Python (`%LOCALAPPDATA%\Programs\Python\...`) or a virtualenv under `%USERPROFILE%` is outside default AppContainer read rules | Restart the worker with `--isolation-read-dir <PYTHON_DIR>` (and a second `--isolation-read-dir <VENV_DIR>` if using a virtualenv) ([design 0074](../design/0074-external-runtime-allowlist-and-gpu-workloads.md)). |
| Worker exits at start-up with `refusing to rewrite the DACL of user folder ... as sandbox_base` | `--sandbox-base-dir` points at an arbitrary directory inside `%USERPROFILE%` instead of an allowlisted OxideSwarm or private `%TEMP%` path (`SEC-17`) | Omit `--sandbox-base-dir` to use `<OXIDESWARM_HOME>\sandboxes`, or point it to a dedicated directory under `%USERPROFILE%\.oxideswarm\sandboxes` or a private `%TEMP%` subdirectory ([design 0021](../design/0021-private-default-sandbox-base.md)). |
| `pytest` logs `PytestCacheWarning` or permission errors writing `.pytest_cache` / `__pycache__` | Sandbox root or imported read-only dirs disallow writing cache files | Pass `-p no:cacheprovider --basetemp=.pytest_tmp` to `pytest` and `--env PYTHONDONTWRITEBYTECODE=1` to `oxideswarm shard`. |
| `oxideswarm shard` fails fast with no matching workers | No connected worker advertises `tool:python`, `pytest`, and `iso:fs` together | Run `oxideswarm workers --json` to verify tags, start workers with `--tag pytest --isolation fs`, or drop `--require-tag pytest` and use the stdlib `unittest` fallback in Step 4. |
| Slow start-up when starting two `--isolation-read-dir` workers simultaneously on one Windows host | Both workers walk the same Python tree to grant capability ACLs at once | Start the second local worker after the first registers, or use one worker per machine with `--max-concurrency 2`. |
