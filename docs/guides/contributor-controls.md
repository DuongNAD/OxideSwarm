# Pause a worker and control contributed compute

## Goal

Pause, resume, inspect, and enforce automatic resource limits (`local_max_cpu_pct`, `hours`, `max_task_hours_per_day`, battery, metered network, `no_gpu_tasks`, and `hold_ends_tasks`) on a local OxideSwarm worker while handing back work cleanly without charging retries.

## Prerequisites

- An OxideSwarm master and at least one running worker (`oxideswarm worker` on Windows 11, macOS, or Linux, `NET-9a` and `NET-9b`).
- Run control commands (`oxideswarm worker pause|resume|status|limits`) as the **same OS user** that started the worker (`crates/worker/src/control.rs`).
- If you run several workers on one machine, give each its own `--name <WORKER_NAME>` (for example `laptop-win` and `helper-win`) so each opens its own control endpoint and its own daily task-hours file (`daily-budget.<WORKER_NAME>.json`).
- On Unix, if the worker runs with a custom `OXIDESWARM_HOME` (such as a USB setup kit service) and `XDG_RUNTIME_DIR` is unset, export the same `OXIDESWARM_HOME` before calling `oxideswarm worker ...` or pass `--control-socket <PATH>`.
- Full CLI flags, endpoint paths, environment variables, and exit codes are in [reference.md](../reference.md).

## Steps

### 1. Check the local worker status

When only one worker control endpoint exists for your user on the machine, bare `oxideswarm worker status` discovers it automatically (`discover_control_worker_name` in `crates/worker/src/control.rs`).

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker status
```

On the worker machine (macOS or Linux shell):

```bash
oxideswarm worker status
```

If more than one worker is running under the same account, target the worker with `--name <WORKER_NAME>` or `--control-socket <PATH>` (and `--json` for structured output):

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker status --name <WORKER_NAME> --json
```

### 2. Pause the worker and hand back running tasks

Use `oxideswarm worker pause` when you need the machine back immediately. The worker stops accepting new tasks, kills running task process trees within `5 s`, and reports each interrupted task back to the master with `Task rejected by worker: paused: <REASON>` so it reruns on another worker without charging a retry (`ControlHandle::pause` in `crates/worker/src/control.rs`, [design 0113](../design/0113-contributor-controls.md)).

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker pause --name <WORKER_NAME> --until 30m --reason "gaming"
```

Accepted `--until <WHEN>` formats (`parse_pause_until` in `crates/worker/src/control.rs`):

- Positive relative duration: `30s`, `5m`, `2h`, `1d`.
- Local 24-hour clock time: `18:00` (if earlier than the current local time, it rolls to tomorrow).
- Future RFC 3339 timestamp: `2026-12-01T23:00:00Z`.

Omit `--until` to keep the worker paused until you run `oxideswarm worker resume`.

### 3. Check cluster visibility while paused or held

A manually paused worker or a worker held by an automatic contributor limit stays connected to the master, tagged `state:paused` after a hold refusal so the scheduler holds back new work (initially `60 s`, doubling up to `10 min` while refusals continue; `crates/master/src/registry.rs`).

On any client or controller machine:

```powershell
oxideswarm workers --master <MASTER_IP>:8088
```

```text
Workers (2 connected, 2 registered):
- Worker [<WORKER_NAME>] (Cores: 12, RAM: 16068MB, GPU: false, Simulated: false) [paused]
  └─ Link: TCP/LAN
- Worker [<SECOND_WORKER>] (Cores: 12, RAM: 16068MB, GPU: false, Simulated: false) [busy]
  └─ Link: TCP/LAN
```

`oxideswarm doctor` emits a `WARN` for each paused worker in `C2` and skips its active probes without failing the check (`paused_worker_check` in `crates/cli/src/doctor.rs`):

On any client or controller machine:

```powershell
oxideswarm doctor --master <MASTER_IP>:8088 --expect-workers 2
```

### 4. Resume the worker

Clearing a manual pause triggers an immediate master reconnect so the master lifts `state:paused` hold-back without waiting for the cooldown timer (`ControlHandle::resume` in `crates/worker/src/control.rs`).

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker resume --name <WORKER_NAME>
```

Expected output:

```text
Worker resumed (state=running, active_tasks=0)
```

### 5. Refuse GPU tasks while keeping CPU work

To keep the GPU free for local use while leaving CPU slots open, inspect and toggle `no_gpu_tasks` over the control endpoint (`oxideswarm worker limits`). The worker saves the setting under `[worker]` in `rusty-grid.toml` (default `~/.oxideswarm/rusty-grid.toml` or `%USERPROFILE%\.oxideswarm\rusty-grid.toml`).

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker limits get --name <WORKER_NAME>
oxideswarm worker limits set --name <WORKER_NAME> no_gpu_tasks true
```

Expected output:

```text
Updated limit 'no_gpu_tasks' (state=running, active_tasks=0)
```

Unlike a full pause, `no_gpu_tasks` only holds back GPU tasks (`Task rejected by worker: no gpu tasks`) and keeps the worker `state:connected` for CPU tasks. To allow GPU tasks again:

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker limits set --name <WORKER_NAME> no_gpu_tasks false
```

### 6. Set automatic contributor limits (`NET-9b`)

Start `oxideswarm worker` with automatic limits directly on the command line (or under `[worker]` in `rusty-grid.toml` / `RUSTY_GRID_*` environment variables, see [reference.md](../reference.md)). The worker validates initial limits upfront, refuses invalid values at start-up with exit code `1`, waits up to `3 s` (`HOST_PROBE_TIMEOUT`) for initial battery and metered probes before registering, and re-evaluates limits every `10 s`, immediately on `limits set`, and on task completion (`crates/worker/src/limits.rs`, `crates/worker/src/client.rs`).

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker `
  --master <MASTER_IP>:8088 `
  --name <WORKER_NAME> `
  --isolation fs `
  --local-max-cpu-pct 80 `
  --hours "mon-fri 18:00-08:00; sat-sun 00:00-24:00" `
  --max-task-hours-per-day 2.0 `
  --no-tasks-on-battery `
  --no-tasks-on-metered
```

1. **Inspect active holds:** locally, `oxideswarm worker status --name <WORKER_NAME>` shows `state=held` with the generic `reason` plus a local `detail` line (such as the wall-clock schedule time or CPU average), whereas refusals sent back to the master use generic category reasons only and never leak your schedule (`LimitsEvaluator::evaluate` in `crates/worker/src/limits.rs`).

2. **Update or clear limits live:** use `oxideswarm worker limits set --name <WORKER_NAME> <KEY> <VALUE>` to change any setting without restarting the worker, and clear optional settings with `none`, `unset`, `null`, or `""`:

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker limits set --name <WORKER_NAME> hours "00:00-24:00"
oxideswarm worker limits set --name <WORKER_NAME> hours none
```

When an update clears an active hold while the worker was held back by the master, the worker closes and re-opens its master session immediately so new tasks can land without waiting (`ControlEvent::LimitsUpdated` in `crates/worker/src/client.rs`).

3. **Hand back running tasks on automatic holds (`hold_ends_tasks`):** by default, automatic holds stop new tasks and let running tasks finish. Set `--hold-ends-tasks` (or `limits set hold_ends_tasks true`) to also kill and hand back running tasks within `5 s` for battery, metered-network, hours, or daily-cap holds; CPU holds (`local_max_cpu_pct`) never end running tasks to prevent oscillation (`design 0113` D2.3).

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker limits set --name <WORKER_NAME> hold_ends_tasks true
```

4. **Daily task-hours state and platform probes:**
   - `--max-task-hours-per-day` stores local calendar-day usage in a private file (`daily-budget.<WORKER_NAME>.json` when `--name` is set, or `daily-budget.json` when unnamed; mode `0600` on Unix and owner-only ACL via `crates/core/src/private_file.rs` on Windows) next to `rusty-grid.toml` or under `$OXIDESWARM_HOME` / `~/.oxideswarm`. Give each worker on a shared home directory its own `--name`.
   - `--no-tasks-on-battery` checks AC/battery power (`GetSystemPowerStatus` on Windows; `/sys/class/power_supply` or `pmset` on Unix). Setting `RUSTY_GRID_NO_BATTERY=1` disables battery probing and causes `--no-tasks-on-battery` to be ignored with a startup warning.
   - `--no-tasks-on-metered` checks OS network cost (`INetworkCostManager` on Windows, NetworkManager `Metered` on Linux). On systems where metered status is unknown (including macOS today), the worker logs once at start-up and treats the network as unmetered.

## Verify

Verified locally on Windows 11 against an isolated loopback cluster (`origin/master` `0c055780`, `oxideswarm worker` with `--isolation fs --no-portal`):

1. Single-worker auto-discovery and manual pause/resume (`NET-9a`):
   - Bare `oxideswarm worker status` exited `0` (`Worker <WORKER_NAME> (<WORKER_UUID>): state=running`, `active_tasks=0, no_gpu_tasks=false`).
   - With two named workers running, bare `oxideswarm worker status` exited `1` listing both names, and `oxideswarm worker pause --name <WORKER_NAME> --until 30m --reason "gaming"` exited `0`, handing back a running `15 s` task in `0.17 s` to `<SECOND_WORKER>` (`exit_code: 0`).
   - `oxideswarm doctor --expect-workers 2 --skip-gpu --skip-spread --skip-throughput` exited `0` with `WARN  C2 Workers  <WORKER_NAME>  worker is paused (state:paused); skipping active probes`.
   - `oxideswarm worker resume --name <WORKER_NAME>` returned `Worker resumed (state=running, active_tasks=0)`, and `oxideswarm worker limits set --name <WORKER_NAME> no_gpu_tasks true|false` updated `[worker]` in `rusty-grid.toml`.

2. Startup validation and live automatic limits (`NET-9b`):

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker --master <MASTER_IP>:8088 --name <WORKER_NAME> --local-max-cpu-pct 101 --no-portal
```

```text
error: Configuration error: --local-max-cpu-pct must be between 1 and 100 (got 101)
```

With `--hours` set outside the current local time (`<OUTSIDE_WINDOW>`) and `--max-task-hours-per-day 2.0`:

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker status --name <WORKER_NAME>
oxideswarm worker limits get --name <WORKER_NAME>
```

```text
Worker <WORKER_NAME> (<WORKER_UUID>): state=held (outside allowed hours)
  active_tasks=0, no_gpu_tasks=false
  detail=local time <DAY> <HH:MM> is outside allowed schedule
```

- When an unpinned task was submitted while `<WORKER_NAME>` was held, the master tagged `<WORKER_NAME>` `[paused]` (`state:paused`), `oxideswarm doctor --expect-workers 1 --skip-gpu --skip-spread --skip-throughput` exited `0` (`3 passed, 1 warnings, 0 failed, 3 skipped`), and the waiting task completed on `<SECOND_WORKER>` (`exit_code: 0`).
- Running `oxideswarm worker limits set --name <WORKER_NAME> hours "00:00-24:00"` cleared `state:paused`, allowed a task pinned to `<WORKER_NAME>` to succeed (`exit 0`), and created `daily-budget.<WORKER_NAME>.json` (`{"day":"<YYYY-MM-DD>","used_ms":3796}`).
- Enabling `hold_ends_tasks true` and switching `hours` outside the current time while a `15 s` task ran on `<WORKER_NAME>` dropped `active_tasks` to `0` (`state=held (outside allowed hours)`) in `0.06 s`, and the task finished on `<SECOND_WORKER>` (`exit_code: 0`).
- Clearing all optional keys (`hours none`, `local_max_cpu_pct none`, `max_task_hours_per_day none`, `no_tasks_on_battery none`, `no_tasks_on_metered none`) and setting `hold_ends_tasks false` removed them cleanly from `[worker]` in `rusty-grid.toml`.
- Starting a worker with `RUSTY_GRID_NO_BATTERY=1` and `--no-tasks-on-battery` printed `Warning: --no-tasks-on-battery is ignored while RUSTY_GRID_NO_BATTERY is enabled`.

3. Error paths exit `1` without touching the master (`exit 6` never occurs because local control commands never use the cluster secret):

- Invalid `--until` (`worker pause --until 0m`): exits `1`.
- Unknown worker (`worker status --name no-such-worker`): exits `1`.
- Ambiguous bare `worker status` with multiple workers active: exits `1`.

4. Recorded macOS Apple Silicon verification (`2026-12-04`, `master` `688ecfeb`, Darwin `aarch64`, 10 cores, 32768 MB RAM, loopback master with `--secret-file`, private `HOME`/`OXIDESWARM_HOME` at mode `0700`, two named workers `mac048-std` and `mac048-iso --isolation fs` controlled over Unix domain sockets via `--control-socket`):

- Submitting a `--max-retries 0` task on `mac048-std` that spawned a background child sleeper and running `oxideswarm worker pause --control-socket <PATH> --reason "contributor live check pause"` terminated the spawned child process group (`alive=false`), handed the task back uncharged to `mac048-iso`, and completed with `exit_code: 0` in `1.79 s`.
- `oxideswarm workers --json` reported `state:paused` on `mac048-std`, `oxideswarm worker status --control-socket <PATH> --json` reported `state: "paused"`, and `oxideswarm doctor --expect-workers 2 --skip-gpu` exited `0` (`8 passed, 1 warnings, 0 failed, 1 skipped`, `WARN C2 Workers mac048-std worker is paused (state:paused); skipping active probes`).
- `oxideswarm worker resume --control-socket <PATH>` cleared `state:paused`, and `oxideswarm worker limits set --control-socket <PATH> local_max_cpu_pct 55` applied live (`Updated limit 'local_max_cpu_pct' (state=running, active_tasks=0)`) with `limits.local_max_cpu_pct: 55` confirmed via `worker status --json` after `2.5 s`.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `worker control (...): The system cannot find the file specified` or `No such file or directory` | No worker is running under that user and `--name`, or the worker runs as another account or custom `OXIDESWARM_HOME` | Start `oxideswarm worker`, pass `--name <WORKER_NAME>`, or pass the exact `--control-socket <PATH>` (for Windows: `\\.\pipe\oxideswarm-<USER>-<WORKER_NAME>`) |
| `several workers have a control endpoint here (...); pass --name <worker> or --control-socket` | More than one named worker control endpoint is active for your OS user | Re-run with `--name <WORKER_NAME>` or `--control-socket <PATH>` |
| Control command works from one terminal on Unix but cannot find the socket in another | Worker and CLI disagree on `XDG_RUNTIME_DIR` or `OXIDESWARM_HOME` (common with USB kit services) | Set the same `OXIDESWARM_HOME` as the worker or pass `--control-socket <PATH>` explicitly |
| `worker pause: --until timestamp is already in the past` or `--until duration must be greater than zero` | Zero duration (`0m`) or past RFC 3339 timestamp passed to `--until` | Pass a positive duration (`30s`, `5m`, `2h`, `1d`), local `HH:MM`, or a future RFC 3339 timestamp |
| `oxideswarm worker` exits `1` on start-up with `Configuration error:` | `--local-max-cpu-pct` outside `1..=100`, `--max-task-hours-per-day` outside `(0, 24]`, or invalid `--hours` syntax | Fix the flag, env var, or `[worker]` value in `rusty-grid.toml` before restarting the worker |
| Running task keeps executing after `local_max_cpu_pct` triggers a hold, even with `--hold-ends-tasks` | CPU holds intentionally never end running tasks to prevent oscillation (`design 0113` D2.3) | Wait for the running task to finish, or run `oxideswarm worker pause` if you need immediate reclamation |
| Two workers hit the daily task-hours limit faster than expected | Both workers run unnamed under the same state directory and share `daily-budget.json` | Give each worker a distinct `--name <WORKER_NAME>` so each tracks `daily-budget.<WORKER_NAME>.json` |
| `--no-tasks-on-battery` never holds tasks | `RUSTY_GRID_NO_BATTERY` is set in the environment (worker prints a startup warning) | Unset `RUSTY_GRID_NO_BATTERY` and restart the worker |
| `--no-tasks-on-metered` logs a startup notice and never holds on macOS | macOS `Network.framework` cost bindings are a follow-up item, so metered status reports unknown there | Use `worker pause`, `--hours`, or `--local-max-cpu-pct` on macOS until macOS metered probing lands |
| Paused worker still receives repeat task offers on a LAN cluster | Master is running an older build without `NET-9a` hold-back (`state:paused`) | Upgrade the master first so `NET-9a` hold-back tracks pause refusals ([design 0113](../design/0113-contributor-controls.md) D3.5) |
| Need to block GPU jobs without pausing CPU jobs | Full pause stops all task types | Resume the worker (`worker resume`) and run `oxideswarm worker limits set --name <WORKER_NAME> no_gpu_tasks true` |
