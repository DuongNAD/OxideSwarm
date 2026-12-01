# Pause a worker and control contributed compute

## Goal

Pause, resume, and inspect a local OxideSwarm worker over its same-user control endpoint, hand back running tasks without charging retries, and refuse GPU tasks while keeping CPU work (`NET-9a`; automatic limits `NET-9b` **Planned**).

## Prerequisites

- An OxideSwarm master and at least one running worker started from a `NET-9a`-capable build (`oxideswarm worker` on Windows 11, macOS, or Linux).
- Run control commands (`oxideswarm worker pause|resume|status|limits`) as the **same OS user** that started the worker (`crates/worker/src/control.rs`).
- If you run several workers on one machine, give each its own `--name <WORKER_NAME>` (for example `laptop-win` and `helper-win`) so each opens its own control endpoint.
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

### 3. Check cluster visibility while paused

A paused worker stays connected and visible to the master, tagged `state:paused` so the scheduler holds back new work (initially `60 s`, doubling up to `10 min` while refusals continue; `crates/master/src/registry.rs`).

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

Clearing a pause triggers an immediate master reconnect so the master lifts `state:paused` hold-back without waiting for the cooldown timer (`ControlHandle::resume` in `crates/worker/src/control.rs`).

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

### 6. Automatic contributor limits (`NET-9b`, **Planned**)

**Planned** (`NET-9b`, pull request 481, [design 0113](../design/0113-contributor-controls.md) D1): once `NET-9b` merges, the worker will also enforce the remaining `[worker]` keys already accepted by `oxideswarm worker limits set`:

- `local_max_cpu_pct` (`--local-max-cpu-pct`)
- `hours` (`--hours`)
- `max_task_hours_per_day` (`--max-task-hours-per-day`)
- `no_tasks_on_battery` (`--no-tasks-on-battery`)
- `no_tasks_on_metered` (`--no-tasks-on-metered`)
- `hold_ends_tasks` (`--hold-ends-tasks`)

Until `NET-9b` merges, only manual `pause`/`resume` and `no_gpu_tasks` are enforced by a running worker.

## Verify

Verified locally on Windows 11 against an isolated loopback cluster (`127.0.0.1:18620`, `oxideswarm worker` with `--isolation fs --no-portal`):

1. Single-worker auto-discovery returns exit code `0`:

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker status
```

```text
Worker <WORKER_NAME> (<WORKER_UUID>): state=running
  active_tasks=0, no_gpu_tasks=false
```

2. With a `15 s` task running on `<WORKER_NAME>` and a second worker `<SECOND_WORKER>` connected, pausing hands the running task back cleanly:

On the worker machine (Windows PowerShell):

```powershell
oxideswarm worker pause --name <WORKER_NAME> --until 30m --reason "gaming"
```

```text
Worker paused until epoch ms <EPOCH_MS> (state=paused, active_tasks=1)
```

In the Windows 11 loopback check, `active_tasks` on `<WORKER_NAME>` dropped to `0` within `0.17 s`, the `15 s` task completed on `<SECOND_WORKER>` with exit code `0`, and `oxideswarm doctor --expect-workers 2 --skip-gpu --skip-spread --skip-throughput` exited `0` with one `WARN`:

```text
  PASS  C1 Connect                                 connected without a cluster secret in 2 ms
  PASS  C2 Workers                                 2 connected (at least 2 expected)
  WARN  C2 Workers            <WORKER_NAME>        worker is paused (state:paused); skipping active probes
  PASS  C3 In-process probe   <SECOND_WORKER>      completed in 0 ms
  PASS  C4 Process probe      <SECOND_WORKER>      started a process and read its output in 3155 ms [iso:fs]
  PASS  C7 Links                                   no relayed link among 2 connected worker(s)
Summary: 5 passed, 1 warnings, 0 failed, 3 skipped
```

3. Resuming returns `<WORKER_NAME>` to `state:connected` (`Worker resumed (state=running, active_tasks=0)`), and a task pinned with `submit --worker <WORKER_NAME> --wait` completes with exit code `0`.

4. Error paths exit `1` without touching the master (`exit 6` never occurs because local control commands never use the cluster secret):

- Invalid deadline (`oxideswarm worker pause --name <WORKER_NAME> --until 0m`): exits `1`.
- Unknown worker (`oxideswarm worker status --name no-such-worker`): exits `1`.
- Multi-worker ambiguity (`oxideswarm worker status` while two named workers run): exits `1` listing both names.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `worker control (...): The system cannot find the file specified` or `No such file or directory` | No worker is running under that user and `--name`, or the worker runs as another account or custom `OXIDESWARM_HOME` | Start `oxideswarm worker`, pass `--name <WORKER_NAME>`, or pass the exact `--control-socket <PATH>` (for Windows: `\\.\pipe\oxideswarm-<USER>-<WORKER_NAME>`) |
| `several workers have a control endpoint here (...); pass --name <worker> or --control-socket` | More than one named worker control endpoint is active for your OS user | Re-run with `--name <WORKER_NAME>` or `--control-socket <PATH>` |
| Control command works from one terminal on Unix but cannot find the socket in another | Worker and CLI disagree on `XDG_RUNTIME_DIR` or `OXIDESWARM_HOME` (common with USB kit services) | Set the same `OXIDESWARM_HOME` as the worker or pass `--control-socket <PATH>` explicitly |
| `worker pause: --until timestamp is already in the past` or `--until duration must be greater than zero` | Zero duration (`0m`) or past RFC 3339 timestamp passed to `--until` | Pass a positive duration (`30s`, `5m`, `2h`, `1d`), local `HH:MM`, or a future RFC 3339 timestamp |
| Paused worker still receives repeat task offers on a LAN cluster | Master is running an older build without `NET-9a` hold-back (`state:paused`) | Upgrade the master first so `NET-9a` hold-back tracks pause refusals ([design 0113](../design/0113-contributor-controls.md) D3.5) |
| Need to block GPU jobs without pausing CPU jobs | Full pause stops all task types | Resume the worker (`worker resume`) and run `oxideswarm worker limits set --name <WORKER_NAME> no_gpu_tasks true` |
