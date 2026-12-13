# Aggregate logs and metrics across workers with `oxideswarm mapreduce`

## Goal

Partition structured log files across multiple OxideSwarm workers with `oxideswarm mapreduce`, run custom Python `--map-cmd` and `--reduce-cmd` stages alongside built-in master-side reducers (`sum`, `max`) under `--isolation fs`, and catch malformed input partitions cleanly.

## Prerequisites

- An OxideSwarm `0.4.7` or later master and one or more workers authenticated with `--secret-file` (see [two-machine-cluster.md](two-machine-cluster.md) and [reference.md](../reference.md#complete-flag-reference); never use `--insecure`).
- **Python 3 on every target worker** for the cross-platform `--map-cmd` / `--reduce-cmd` examples below. Built-in mappers (`word_count`, `line_count`, `identity`) and shell-script stages (`--mapper ./map.sh`, `--reducer ./reduce.sh`) invoke `sh -c` on workers (`crates/master/src/mapreduce.rs`), which requires a POSIX `sh` on the worker; `--map-cmd` and `--reduce-cmd` execute any installed program directly on Windows, macOS, and Linux ([design 0016](../design/0016-mapreduce-cli-script-shipping.md)).
- On Windows workers with `--isolation fs`, if Python is installed inside a user profile directory (for example `%LOCALAPPDATA%\Programs\Python\Python313`), pass `--isolation-read-dir` pointing to that exact version directory ([design 0074](../design/0074-external-runtime-allowlist-and-gpu-workloads.md)).
- You can practice on a single machine by setting `<MASTER_IP>` to `127.0.0.1` and starting two workers with distinct `--name`, `--sandbox-base-dir`, and `--no-portal`.

## Steps

### 1. Start two isolated workers

On Windows worker 1 (`mr-w1`, PowerShell):

```powershell
oxideswarm.exe worker `
  --master <MASTER_IP>:8088 `
  --name mr-w1 `
  --isolation fs `
  --isolation-read-dir "$env:LOCALAPPDATA\Programs\Python\Python313" `
  --max-concurrency 2 `
  --no-portal `
  --sandbox-base-dir "$env:LOCALAPPDATA\OxideSwarm\sandboxes\mr-w1" `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret"
```

On Windows worker 2 (`mr-w2`, PowerShell):

```powershell
oxideswarm.exe worker `
  --master <MASTER_IP>:8088 `
  --name mr-w2 `
  --isolation fs `
  --isolation-read-dir "$env:LOCALAPPDATA\Programs\Python\Python313" `
  --max-concurrency 2 `
  --no-portal `
  --sandbox-base-dir "$env:LOCALAPPDATA\OxideSwarm\sandboxes\mr-w2" `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret"
```

On macOS or Linux workers, start each worker with `--isolation fs`, `--max-concurrency 2`, and `--secret-file ~/.oxideswarm/cluster.secret`.

### 2. Create sample structured log files on the client

Each log line has four whitespace-separated fields: `<TIMESTAMP> <LEVEL> <SERVICE> <LATENCY_MS>`.

On the client machine (PowerShell), create `logs\service.log` (40 lines) and split copies `logs\node_a.log` and `logs\node_b.log`:

```powershell
New-Item -ItemType Directory -Force -Path .\logs | Out-Null
python -c "import pathlib; entries = [('INFO','auth',12),('INFO','api',24),('WARN','db',85),('INFO','api',18),('ERROR','db',210),('INFO','auth',15),('INFO','api',30),('DEBUG','auth',9),('WARN','api',95),('INFO','db',42),('INFO','auth',11),('ERROR','api',180),('INFO','db',38),('DEBUG','db',22),('INFO','api',27),('WARN','auth',64),('INFO','auth',14),('INFO','api',21),('ERROR','db',240),('INFO','db',45),('INFO','api',19),('DEBUG','api',13),('WARN','db',110),('INFO','auth',16),('INFO','api',25),('INFO','db',40),('ERROR','auth',130),('INFO','api',22),('WARN','api',88),('INFO','db',36),('DEBUG','auth',8),('INFO','auth',13),('INFO','api',29),('ERROR','db',195),('INFO','db',41),('WARN','auth',72),('INFO','api',20),('INFO','auth',17),('DEBUG','api',10),('INFO','db',39)]; lines = [f'2026-12-05T00:00:{i:02d}Z {l} {s} {m}' for i,(l,s,m) in enumerate(entries)]; pathlib.Path('logs/service.log').write_text('\n'.join(lines)+'\n'); pathlib.Path('logs/node_a.log').write_text('\n'.join(lines[:20])+'\n'); pathlib.Path('logs/node_b.log').write_text('\n'.join(lines[20:])+'\n')"
```

### 3. Count log levels across 4 partitions with a built-in master reducer

Each map task receives one partition of `logs\service.log` on `stdin` and writes `key<TAB>value` (or JSON `{"key": ..., "value": ...}`) lines on `stdout` (`parse_map_output` in `crates/master/src/mapreduce.rs`). Built-in reducers (`sum`, `count`, `max`, `min`, `concat`) run directly on the master without spawning reduce tasks on workers.

On the client machine (PowerShell):

```powershell
oxideswarm.exe mapreduce `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --input .\logs\service.log `
  --chunks 4 `
  --map-cmd "python.exe -c `"import sys; [print(l.split()[1] + chr(9) + '1') for l in sys.stdin if l.strip()]`"" `
  --reducer sum `
  --timeout-secs 120 `
  --json
```

Expected JSON output (`output` counts all 40 lines across 4 map partitions):

```json
{
  "job_id": "<JOB_UUID>",
  "status": "Completed",
  "output": {
    "DEBUG": 5,
    "WARN": 6,
    "ERROR": 5,
    "INFO": 24
  },
  "map_tasks_total": 4,
  "map_tasks_completed": 4,
  "reduce_tasks_total": 4,
  "reduce_tasks_completed": 4,
  "execution_time_ms": 62247
}
```

### 4. Run a custom worker `--reduce-cmd` for per-service latency statistics

When `--reduce-cmd` (or `--reducer <SCRIPT>`) is given, the master groups intermediate values by key and dispatches one reduce task per key to connected workers, passing `{"key": "<KEY>", "values": [...]}` as JSON on `stdin` (`reduce_task_spec` in `crates/master/src/mapreduce.rs`).

On the client machine (PowerShell):

```powershell
oxideswarm.exe mapreduce `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --input .\logs\service.log `
  --chunks 4 `
  --map-cmd "python.exe -c `"import sys; [print(p[2] + chr(9) + p[3]) for l in sys.stdin if len(p:=l.split())==4]`"" `
  --reduce-cmd "python.exe -c `"import json,sys; d=json.load(sys.stdin); v=d['values']; print(json.dumps({'count':len(v),'mean_ms':round(sum(v)/len(v),1),'max_ms':max(v)}))`"" `
  --timeout-secs 120 `
  --json
```

Expected JSON `output`:

```json
{
  "db": { "count": 13, "max_ms": 240, "mean_ms": 87.9 },
  "api": { "count": 15, "max_ms": 180, "mean_ms": 41.4 },
  "auth": { "count": 12, "max_ms": 130, "mean_ms": 31.8 }
}
```

### 5. Combine multiple `--input` files and handle malformed partitions

Pass repeatable `--input` flags to aggregate several files in one job (`--chunks <N>` sets the total number of map partitions across the combined input, not partitions per file).

On the client machine (PowerShell), compute peak latency per service across `node_a.log` and `node_b.log` with the built-in `max` reducer:

```powershell
oxideswarm.exe mapreduce `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --input .\logs\node_a.log `
  --input .\logs\node_b.log `
  --chunks 2 `
  --map-cmd "python.exe -c `"import sys; [print(p[2] + chr(9) + p[3]) for l in sys.stdin if len(p:=l.split())==4]`"" `
  --reducer max `
  --timeout-secs 120 `
  --json
```

If any map partition exits non-zero (for example, a strict mapper encountering a malformed row), the master cancels remaining in-flight partitions, skips the reduce phase (`reduce_tasks_total: 0`), exits `1`, and reports the failing partition index and `stderr` message in `error`.

When stopping Windows `--isolation fs` workers afterward, revoke the `oxideswarm.toolchain` ACL grants on the worker host (PowerShell):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File windows\revoke-isolation-acls.ps1 -RemoveManifest
```

## Verify

On the client machine (PowerShell), confirm Step 3's totals sum to `40` and Step 5's `max` latencies match Step 4's per-service `max_ms` values (`auth=130`, `api=180`, `db=240`). On macOS or Linux workers with `sh`, you can also verify the built-in `word_count` + `sum` pipeline directly:

```bash
oxideswarm mapreduce \
  --master <MASTER_IP>:8088 \
  --secret-file "$HOME/.oxideswarm/cluster.secret" \
  --input "alpha beta alpha" \
  --input "beta gamma alpha" \
  --chunks 2 \
  --mapper word_count \
  --reducer sum \
  --json
```

Expected output (`alpha: 3`, `beta: 2`, `gamma: 1`, exit `0`).

### Recorded run

Run on 2026-12-05 UTC on a Windows 11 laptop using an isolated loopback cluster (ephemeral TCP and dashboard ports, `--discovery-port 0`, `--state-dir`, `--secret-file`, no `--insecure`) built from unmodified `origin/master` (`oxideswarm 0.4.7`, code identical to `8f217e7c`):

| Field | Value |
|---|---|
| Host hardware and OS | Laptop with Intel Core i7-1355U, 16 GB RAM, Windows 11 Home x86_64 |
| Binary | `oxideswarm 0.4.7` (debug build, `688ecfeb` / `8f217e7c`) |
| Python runtime on workers | CPython `3.13.3`, allowlisted via `--isolation-read-dir` |
| Workers | `mr-w1` and `mr-w2` (`--isolation fs --max-concurrency 2 --no-portal`, distinct private `--sandbox-base-dir`) |
| Input dataset | `service.log` (40 lines across 4 levels and 3 services), split into `node_a.log` + `node_b.log`, plus `corrupt.log` with 1 malformed row at line 26 |

| Scenario | Command focus | Client exit | Wall clock | Master `execution_time_ms` | Tasks | Result |
|---|---|---|---|---|---|---|
| Log level counts | `--input service.log --chunks 4 --map-cmd <py> --reducer sum` | `0` | `62.283 s` | `62247` | `4/4` map, `4/4` master reduce | `{"INFO": 24, "WARN": 6, "ERROR": 5, "DEBUG": 5}` |
| Per-service latency stats | `--input service.log --chunks 4 --map-cmd <py> --reduce-cmd <py>` | `0` | `123.590 s` | `123550` | `4/4` map, `3/3` worker reduce | `db`: `13` (`mean 87.9`, `max 240`), `api`: `15` (`mean 41.4`, `max 180`), `auth`: `12` (`mean 31.8`, `max 130`) |
| Multi-file max latency | `--input node_a.log --input node_b.log --chunks 2 --map-cmd <py> --reducer max` | `0` | `34.424 s` | `34356` | `2/2` map, `3/3` master reduce | `{"auth": 130, "api": 180, "db": 240}` |
| Malformed log row | `--input corrupt.log --chunks 4 --map-cmd <strict-py> --reducer max` | `1` | `65.505 s` | `65451` | `2/4` map completed, `0/0` reduce | Failed cleanly: `Map partition 2 failed with exit code 1: bad row: 2026-12-05T00:00:25Z CORRUPT_ROW_WITHOUT_FIELDS` |

After stopping both workers, `windows\revoke-isolation-acls.ps1` revoked the worker manifests and the Python directory, and `icacls` confirmed zero remaining `oxideswarm.toolchain` capability SIDs on the Python installation.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| Built-in `--mapper word_count` fails on Windows workers (`program 'sh' was not found`) | Built-in mappers and `--mapper ./script.sh` invoke `sh -c` on the worker (`crates/master/src/mapreduce.rs`) | Use `--map-cmd "python.exe -c ..."` (or another installed binary) on Windows workers, or route built-in shell mappers to macOS/Linux workers. |
| `Map partition <N> produced more output than a worker captures and it was truncated` | A single map partition exceeded the worker's stdout capture cap (`design 0022`), so the master refused partial aggregation | Increase `--chunks <N>` or pre-aggregate counts inside the mapper before printing `key\tvalue` lines. |
| `Invalid --map-cmd ...: unclosed quote` | Shell quoting ate or mismatched quotes inside `--map-cmd` or `--reduce-cmd` | Escape inner quotes for your shell (`\"` in PowerShell) or invoke a short staged script; see `split_command_line` in `crates/cli/src/cli_app/mapreduce.rs`. |
| Windows AppContainer worker fails to start `python.exe` | Per-user Python under `%LOCALAPPDATA%` is not allowlisted for AppContainer reads | Restart the worker with `--isolation-read-dir "$env:LOCALAPPDATA\Programs\Python\Python313"` (exact version directory). |
| Expected key missing from `--reducer sum`, `max`, or `min` output | Every emitted value for that key was non-numeric or non-finite (`reduce_builtin` skips non-numeric values rather than fabricating `0`) | Emit plain numeric values (`1`, `42`, `3.5`) after the tab delimiter in mapper output, or use `--reducer count` / `--reducer concat`. |
| `--chunks 0` rejected immediately | Partition count must be at least `1` | Pass `--chunks 1` or higher (default `4`; see [reference.md](../reference.md#inspection-mapreduce-doctor-secret-mode--mcp-subcommands)). |
