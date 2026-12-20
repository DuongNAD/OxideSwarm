# APP-6 Dry Run: Participant One-Pager

A plain-language reference for people joining a small OxideSwarm research-campaign dry run ([pilot campaign README](../../benchmarks/campaigns/2026-11-pilot/README.md), [Is OxideSwarm safe to run?](is-it-safe.md)). Only join a cluster operated by an organiser you know and trust.

## 1. What runs on your machine

- **One deterministic CPU program:** the organiser builds one fixed release binary (`run_esel1_experiment`, Anima Engine commit `963f436e`) for your OS and CPU architecture, verifies its **SHA-256** hash against the campaign manifest before every run, and stages it with each task. (An initial dry run may use the tiny built-in Python script [`standin_workload.py`](../../benchmarks/campaigns/2026-11-pilot/standin_workload.py).)
- **Every result is cross-checked (`--verify 1`):** each work unit runs on two machines of the same OS and architecture and is accepted only when both output checksums match.
- **Strict pilot rules:** deterministic CPU only (`ANIMA_USE_GPU=0`, `--no-gpu`), no secrets or private files in task inputs (the driver refuses `.env`, `*.secret`, and `invite.oxs`), no usage telemetry, and no silent auto-updates.

## 2. How your worker stays confined (`--no-gpu --isolation fs`)

Start your worker with **OS filesystem isolation**, **GPU disabled**, and a **separate pilot folder** so any existing `~/.oxideswarm` stays untouched:

- **macOS / Linux:**
  ```bash
  export OXIDESWARM_HOME="$HOME/.oxideswarm-pilot"
  oxideswarm join --code <6-DIGIT-CODE> --pair-host <ORGANISER_HOST>:<PORT>
  oxideswarm worker --no-gpu --isolation fs --max-concurrency 2 --task-priority below-normal --no-portal --name <YOUR_LABEL>
  ```
- **Windows (PowerShell, non-elevated terminal):**
  ```powershell
  $env:OXIDESWARM_HOME = "$env:USERPROFILE\.oxideswarm-pilot"
  oxideswarm join --code <6-DIGIT-CODE> --pair-host <ORGANISER_HOST>:<PORT>
  oxideswarm worker --no-gpu --isolation fs --max-concurrency 2 --task-priority below-normal --no-portal --name <YOUR_LABEL>
  ```
  *(If the organiser's trial runs `--isolation fs+net`, replace `--isolation fs` with `--isolation fs+net` to block task outbound network sockets as well. If an isolated Windows dry run uses the Python stand-in installed under `%LOCALAPPDATA%`, add `--isolation-read-dir "<PYTHON_DIR>"`. Never pass `--insecure` off loopback.)*

**Optional quiet-machine limits ([contributor-controls.md](contributor-controls.md)):** add `--local-max-cpu-pct 50`, `--no-tasks-on-battery`, `--no-tasks-on-metered`, or `--hours "mon-fri 18:00-08:00"`.

## 3. What is visible and what is published

- **Visible live to the organiser's master:** your chosen `--name`, OS/architecture, core count, RAM, CPU/battery status, IP or relay path, and online time ([docs/SECURITY.md](../SECURITY.md)).
- **Published in the campaign report:** anonymous participant aliases (`P1`, `P2`, ...) only, OS/architecture, core count, link kind, task counts, timings, and verification outcomes. Real names, hostnames, usernames, worker names, UUIDs, and IP addresses are scrubbed.

## 4. How to pause, leave, and remove everything

You can stop at any moment without affecting the rest of the campaign (in-flight units are reassigned automatically):

- **Pause temporarily (hands back running tasks within 5 s):**
  ```bash
  oxideswarm worker pause --until 2h --reason "using machine"
  oxideswarm worker resume
  ```
- **Stop immediately:** press `Ctrl+C` in the worker terminal (or quit `oxideswarm-tray` if running). Ask the organiser to revoke your enrolled key (`oxideswarm members revoke <ID>`).
- **Remove everything per OS:**
  - **Windows:** after stopping all workers, if you ran `--isolation fs`, revoke recorded read-only toolchain ACL grants first (`powershell -ExecutionPolicy Bypass -File windows\revoke-isolation-acls.ps1`, or run `Uninstall OxideSwarm.cmd` for a USB kit); then delete `%USERPROFILE%\.oxideswarm-pilot`, `%LOCALAPPDATA%\OxideSwarm`, `%LOCALAPPDATA%\oxideswarm`, and remove `OxideSwarm\bin` from User `Path`.
  - **macOS:** unload any optional LaunchAgent (`launchctl bootout "gui/$(id -u)/com.oxideswarm.worker" 2>/dev/null || true`, or run `Uninstall OxideSwarm.command` for a USB kit); then `rm -rf ~/.oxideswarm-pilot ~/.local/bin/oxideswarm ~/.local/bin/rusty-grid ~/.local/bin/ox-mode ~/Library/Caches/oxideswarm`.
  - **Linux:** disable any optional user unit (`systemctl --user disable --now oxideswarm-worker oxideswarm-usb-worker 2>/dev/null || true`); then `rm -rf ~/.oxideswarm-pilot ~/.local/bin/oxideswarm ~/.local/bin/rusty-grid ~/.local/bin/ox-mode ~/.cache/oxideswarm`.
