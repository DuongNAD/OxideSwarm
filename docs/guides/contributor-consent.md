# What Running an OxideSwarm Worker Means on Your Machine

> **Status:** Draft (`P2.4`, awaiting owner approval before sharing with friends or outside contributors).

Before you join someone else's OxideSwarm cluster, read this sheet. You should only join a cluster operated by a person or team you trust, and you can pause, stop, or uninstall at any time without giving a reason.

## 1. What runs on your machine

- **One user-space worker binary (`oxideswarm` / `oxideswarm.exe`):** connects outbound to the cluster master, advertises your machine's basic hardware summary (OS, CPU architecture, core count, RAM, optional GPU model/usable VRAM, and detected developer tools such as `cargo` or `python`), and runs tasks assigned by the master.
- **Tasks sent by enrolled clients of that cluster:** arbitrary commands, scripts, builds, tests, or batch jobs submitted by people who have client access to that cluster.
- **No usage telemetry and no silent auto-updates:** OxideSwarm sends zero analytics or usage beacons. Binaries never update themselves in the background — an update only runs if you explicitly run `oxideswarm update` or the USB kit's `Update OxideSwarm` script ([design 0118](../design/0118-remote-update.md)).

## 2. Under which OS account it runs

- **Your own standard user account only.** Installers (`scripts/install.sh`, `scripts/install.ps1`, and the USB setup kit) never ask for `sudo` or Windows Administrator (UAC) elevation, never edit system firewall rules, and never install system-wide services.
- **Autostart (USB setup kit only):**
  - If you run `oxideswarm worker` manually in a terminal, nothing starts at login; closing the terminal or pressing `Ctrl+C` stops it.
  - If you install from a USB setup kit, it registers a **current-user** login entry only (Windows `HKCU\...\Run`, macOS user `LaunchAgent`, or Linux `systemd --user`), unless it is a trial kit configured without autostart.

## 3. What tasks can read and write (isolation and its limits)

Always run contributed workers with `--isolation fs` (the default in USB setup kits):

- **macOS (`--isolation fs`):** OS Seatbelt (`sandbox-exec`) confines task writes to the task's own temporary sandbox (and persistent workspace folder if you also pass `--workspaces`), denying writes elsewhere and blocking reads of `~/.oxideswarm`, SSH keys, and personal home directories.
- **Linux (`--isolation fs`):** Landlock, `seccomp`, and user/mount namespaces confine writes to the task sandbox and block access to host secrets and personal files.
- **Windows (`--isolation fs`):** Each task runs inside a per-task **Windows AppContainer** with NTFS ACLs and a private Desktop, preventing tasks from reading your user profile, clipboard, or other processes' windows/memory. Read-only access is granted only to declared toolchain directories (for example Rust/Git) recorded in `windows_acl_grants.txt` so every grant can be revoked on uninstall.

**Honest security caveats ([docs/SECURITY.md](../SECURITY.md)):**

- **No independent security review has been published yet.** The handshake, encrypted record layer, and OS isolation rest on OxideSwarm's own tests, fuzz targets, and design records.
- **If `--isolation off` is used** (or if a machine cannot use OS isolation and falls back to `off`), tasks run with the same filesystem permissions as your OS user account. Never accept `--isolation off` on a machine whose personal files you would not share with the cluster operator.
- **Process cleanup:** Each task runs inside a tracked process tree (Job Object on Windows, process group + lifeline pipe on Unix) so stopping a task or worker cleans up child processes within seconds.

## 4. Power, laptop sleep, and network use

- **Battery and idle sleep:**
  - By default, a worker prevents **idle** sleep only while a task is actively running **and** the machine is on mains power (`PWR-4`). It never keeps the machine awake while idle, never keeps it awake on battery, and never blocks lid-close or manual sleep.
  - When your laptop sleeps or shuts down, the worker drains/hands back running tasks cleanly (`PWR-3`) so the master reschedules them elsewhere.
  - Pass `--no-tasks-on-battery` (or set it live via `oxideswarm worker limits set no_tasks_on_battery true`) to stop accepting new tasks whenever unplugged.
- **CPU, hours, daily cap, and GPU limits ([contributor-controls.md](contributor-controls.md)):**
  - You can cap background CPU (`--local-max-cpu-pct <1..100>`), restrict active hours (`--hours "mon-fri 18:00-08:00; sat-sun 00:00-24:00"`), cap daily task hours (`--max-task-hours-per-day <H>`), disable GPU tasks (`--no-gpu` or `worker limits set no_gpu_tasks true`), or pause on metered networks (`--no-tasks-on-metered` on Windows and Linux).
- **Network traffic:**
  - Workers make **outbound** connections only (no inbound firewall ports required on your machine).
  - All traffic beyond loopback is authenticated and encrypted (Noise `IK` with your machine's `node.key`, or cluster-secret handshake).
  - Across different networks (`--p2p`), encrypted QUIC traffic may traverse a public `iroh`/n0 relay (or the cluster operator's self-hosted `--relay-url`) when direct NAT traversal cannot connect. A relay sees IP addresses and byte counts, never task commands, inputs, or outputs.

## 5. How to pause, stop, and uninstall completely

You remain in full control at every step:

### Pause temporarily (hands back running tasks within 5 s, keeps your install)

```bash
# macOS / Linux (or when oxideswarm is on PATH)
oxideswarm worker pause --until 2h --reason "using laptop"
oxideswarm worker resume
```

```powershell
# Windows USB-kit install (default folder; USB kits do not edit PATH)
& "$env:LOCALAPPDATA\OxideSwarm-USB\bin\oxideswarm.exe" worker pause --until 2h --reason "using laptop"
& "$env:LOCALAPPDATA\OxideSwarm-USB\bin\oxideswarm.exe" worker resume
```

### Stop the worker immediately

- **Terminal run:** press `Ctrl+C` in the worker terminal.
- **USB kit / background install:**
  - Windows: `Stop-Process -Id (Get-Content "$env:LOCALAPPDATA\OxideSwarm-USB\run\worker.pid")`
  - macOS: `launchctl bootout gui/$(id -u)/com.oxideswarm.worker` (or run `Uninstall OxideSwarm.command`)
  - Linux: `systemctl --user stop oxideswarm-worker`

### Uninstall everything and revoke access

1. **USB setup kit install:**
   - **Windows:** double-click `Uninstall OxideSwarm.cmd` (or run `powershell -ExecutionPolicy Bypass -File uninstall.ps1`). This stops the worker, removes logon autostart, revokes every Windows AppContainer toolchain ACL grant recorded in `windows_acl_grants.txt`, and deletes the install folder and `node.key`.
   - **macOS:** double-click `Uninstall OxideSwarm.command` (or run `bash uninstall.sh`).
   - **Linux:** run `bash uninstall.sh`.
2. **Install-script / manual binary install (`install.sh` / `install.ps1`):**
   - Stop the worker (`Ctrl+C`).
   - Delete the installed binaries (`~/.local/bin/oxideswarm`, `rusty-grid`, `ox-mode` on macOS/Linux; `%LOCALAPPDATA%\OxideSwarm\bin` on Windows) and `~/.oxideswarm` (`%USERPROFILE%\.oxideswarm` on Windows) plus any cached workspace directory (`~/Library/Caches/oxideswarm`, `~/.cache/oxideswarm`, or `%LOCALAPPDATA%\oxideswarm`).
   - On Windows, if you ran with `--isolation fs`, also revoke any recorded read-only toolchain ACL grants by running `windows/revoke-isolation-acls.ps1` before deleting `%USERPROFILE%\.oxideswarm\windows_acl_grants.txt`.
3. **Cluster side:** Ask the cluster operator to revoke your machine key (`oxideswarm members revoke <member_id>`). Even before they do, deleting your local `node.key` and stopping the worker prevents any further connections from your machine.
