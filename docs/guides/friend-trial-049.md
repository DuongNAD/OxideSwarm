# Run a one-week friend trial of the 0.4.9 kit (TRIAL-1)

Status: Draft (`TRIAL-1`, planning guide for the `0.4.9` USB setup kit and `UPD-1` network update trial).

## Goal

Validate OxideSwarm `0.4.9` on 2–5 trusted friends' everyday Windows, macOS, and Linux machines over seven days — measuring unassisted USB kit setup, daily coexistence, verified network updates (`UPD-1`), and clean stop/revoke/uninstall — without collecting secrets or personal data.

## Prerequisites

- **Signed baseline release (`Q109` / `Q111`, `#651`):** `v0.4.9` shipped before the owner's offline ed25519 release signing key ceremony, so `v0.4.9` binaries ship with the fail-closed placeholder key (exiting `21` on `oxideswarm update`). The first release carrying the compiled-in verifying key and offline-signed `SHA256SUMS.sig` on GitHub Releases is `v0.4.10`+ ([design 0118](../design/0118-remote-update.md), [cut-a-release.md](cut-a-release.md)); existing `v0.4.9` kits must upgrade once offline (`install.ps1 -Update -Offline` / `install.sh --update --offline`) or from the verified archive before exercising online `UPD-1`.
- **Planned mid-week patch release (Day 3–4, e.g. `0.4.10.1` or `0.4.11`):** a minimal offline-signed release after the signed baseline so participants exercise a real online `UPD-1` upgrade, not only the up-to-date `--check` no-op path.
- **Host master running `0.4.9`+:** reachable on LAN or via `--p2p` relay, using `ENROLL-1` per-machine invites ([design 0051](../design/0051-machine-identity-and-invites.md)) rather than sharing a raw cluster secret.
- **Target cohort (who participates):** 2–5 trusted friends on personal daily-driver machines (a mix of Windows 11 `x86_64` and macOS `arm64`/`x86_64`, plus Linux `x86_64` if available; a mix of LAN and remote/NAT networks over P2P).
- **Explicit trust briefing before Day 0:** walk through [contributor-consent.md](contributor-consent.md) so every participant understands what runs, under which account, what it can read, and how to pause, uninstall, or leave at any moment.

## Steps

### 1. Build and hand out the `0.4.9` kit (which kit)

Host machine (pass the LAN address friends reach via `--master`, plus `--p2p-ticket-file <PATH>` for remote/NAT friends; if `--download` cannot reach GitHub directly, use `--archives <DIR>` containing all four non-GPU platform archives and `SHA256SUMS`):

```bash
oxideswarm usb create <stick-or-staging-dir> --master <HOST_LAN_IP:8088> --machines 5 --expires 7d --isolation fs --download
```

Send each participant:

1. One `0.4.9` USB setup kit (physical USB stick or verified archive; on single-drive Windows laptops unpacked onto `C:`, accept the default `%LOCALAPPDATA%\OxideSwarm-USB` folder) containing:
   - Per-user, non-admin installer (`Install OxideSwarm.cmd` on Windows, `Install OxideSwarm.command` on macOS, `bash install.sh` on Linux) installing into a private per-user folder with private `OXIDESWARM_HOME` ([design 0053](../design/0053-usb-setup-kit.md), [add-a-machine.md](add-a-machine.md)).
   - Online-first network updater (`Update OxideSwarm.cmd` / `Update OxideSwarm.command` / `bash install.sh --update`, `UPD-1c`): calls `oxideswarm update --check --json` then `oxideswarm update --yes --no-restart` (ed25519 + SHA-256 verified, never a downgrade), leaves running workers untouched with zero downtime when already current, fails closed (`exit 21`) on any verification error, and falls back to the verified stick archive only when offline (`exit 20`) or explicitly passed `-Offline` / `--offline`.
   - Clean uninstaller (`Uninstall OxideSwarm.cmd` / `Uninstall OxideSwarm.command` / `uninstall.sh`).
   - Explicit opt-in choices during install for the `-gpu` build and bundled private developer tools (Windows kit). Contributor tray app integration (`oxideswarm-tray`, [design 0112](../design/0112-tray-app-for-contributors.md), `TRAY-3`) provides one-click pause/resume, fullscreen guard, keep-awake toggle, and CPU/RAM limits once packaged into release archives and USB kits; until `TRAY-3` packaging ships, friends use the CLI control commands in Step 4.
2. The **4-word invite passphrase** over a separate channel (voice call or encrypted chat — never written on the USB stick or sent in the same message as the archive).

Hard install invariants across every participant machine:

- Sandbox isolation defaults to `--isolation fs` (AppContainer on Windows, Seatbelt on macOS, Landlock/namespaces on Linux); any fallback to `off` is recorded loudly.
- Current-user logon autostart only (HKCU `Run`, user `LaunchAgent`, `systemd --user`); zero UAC/`sudo` elevation and zero firewall edits.
- Zero silent auto-updates ([design 0118](../design/0118-remote-update.md) D2): binaries update only when the participant runs `Update OxideSwarm` or `oxideswarm update`.

### 2. Run the seven-day trial schedule

| Window | Activity | Primary Goal |
| :--- | :--- | :--- |
| **Day 0 (Setup)** | Friend runs `Install OxideSwarm`, enters the 4-word passphrase, confirms master fingerprint and 6-digit pairing check out-of-band while the host runs `oxideswarm members pending` and `oxideswarm members approve <pending_id> --code <6-digit> --fingerprint <master_fp>`, connects, runs `oxideswarm doctor` (if client role), and tests pausing/resuming once. | Measure unassisted join rate, time-to-first-join, OS warning friction, link type, and isolation defaults. |
| **Days 1–2 (Baseline)** | Normal daily computer use while the host runs light benign workloads (short shell probes, 1–64 MiB blob roundtrips, occasional `--build-once` Rust shard, optional GPU task on opted-in workers). | Measure task reliability, sleep/wake/reboot rejoin ([design 0121](../design/0121-worker-sleep-resilience.md)), and desktop/laptop coexistence. |
| **Days 3–4 (Network Update `UPD-1`)** | Host upgrades master first, then publishes the signed patch release (`0.4.9.1`/`0.4.10`). Friends click `Update OxideSwarm` once *before* the release (confirming `exit 0` already-up-to-date zero-downtime reuse) and once *after* (confirming live online download, signature/hash verification, binary swap, and automatic rejoin). One volunteer optionally runs `oxideswarm update --rollback --yes` then updates forward again. | Validate `UPD-1a`/`1b`/`1c` end-to-end across real machines without shipping a new stick. |
| **Days 5–6 (Sustained Load)** | Normal daily use on the updated release, exercising pause/resume, fullscreen guard, and battery/mains transitions. | Confirm post-update stability, flat RSS, and zero duplicate workers after reboots. |
| **Day 7 (Wrap-up & Stop)** | Record final RSS and version, collect the 3-minute wrap-up card, and have friends who are finishing uninstall cleanly while the host revokes exited members. | Confirm clean exit, zero leftovers, and Go/No-Go exit criteria. |

### 3. Measure what matters (what to measure)

Tag all records with anonymized aliases (`friend-1`, `friend-2`, ...) and broad platform labels (`win11-x64-laptop`, `macos-arm64-laptop`, `linux-x64-desktop`) only.

1. **Joins & first-run setup:** first-run success rate without troubleshooting, wall-clock minutes to `state:connected`, retries and SmartScreen/Gatekeeper prompts, observed link classification (`TCP/LAN`, `Direct P2P (QUIC)`, `Relay (DERP)`), and active isolation mode (`fs` vs `off`).
2. **Tasks & daily coexistence:** accepted/completed/failed/cancelled/retried/duplicated counts per worker (target: `0` lost, `0` duplicated), `p50`/`p90`/`p99` latency by link kind and task class, offline -> online recovery time after sleep/wake or reboot, and friend intrusiveness rating (`1` invisible to `5` annoying).
3. **Network updates (`UPD-1`):**
   - No-op up-to-date run: exit code `0`, stick archive skipped, existing worker PID kept running without duplicate processes.
   - Online upgrade (`0.4.9` -> patch): exit code `0`, wall-clock time, ed25519 + SHA-256 verification outcome, `oxideswarm --version` before/after, `<exe>.previous` presence, and rejoin time.
   - Failure exit classification if any occur (`1` general, `2` CLI/legacy, `20` offline fallback, `21` verification fail-closed with prior binary intact).
4. **Crashes, memory stability & uninstall:** unexpected worker/tray exits per 24 worker-hours, steady-state RSS on Day 0 vs Day 3 vs Day 7 (MiB), orphan child or duplicate worker count, and leftover files/processes/autostart entries after uninstall.

Keep friend reporting under **10 minutes total for the whole week** via three brief touchpoints (Day 0 setup card, Day 3–4 update ping, Day 7 wrap-up card) plus passive host-side snapshots:

```bash
oxideswarm status --json
oxideswarm workers --json
```

#### Privacy & security exclusions (never collected)

- **Never collect secrets or credentials:** no `node.key`, `cluster.secret`, `invite.oxs`, 4-word passphrases, `join.token`, Admin/Bearer dashboard tokens, or P2P tickets in logs, screenshots, PRs, or reports.
- **Never inspect personal content or host activity:** no files outside OxideSwarm's own install/sandbox directories, no shell/browser history, no clipboard, no environment dumps, and no running application names or window titles (record only the boolean fullscreen-paused state).
- **Never publish identifying metadata:** replace real names, OS usernames, hostnames, profile paths, MAC addresses, and raw IPs with neutral aliases (`friend-1`, `<install-root>`).
- **Never escalate privileges or weaken OS protections:** no Administrator/`sudo` installs, no firewall edits, and no antivirus/SmartScreen exclusions.

### 4. Stop, revoke, or uninstall at any time (how to stop it)

A friend or the host can halt participation immediately at any point during the week:

- **Friend pauses work temporarily (keeps install):** click **Pause** in the tray menu (when `oxideswarm-tray` is installed) or run the installed per-user binary (USB kits do not edit `PATH`):

  ```powershell
  # Windows USB-kit install (default folder)
  & "$env:LOCALAPPDATA\OxideSwarm-USB\bin\oxideswarm.exe" worker pause
  & "$env:LOCALAPPDATA\OxideSwarm-USB\bin\oxideswarm.exe" worker resume
  ```

  ```bash
  # macOS / Linux (or when oxideswarm is on PATH)
  oxideswarm worker pause
  oxideswarm worker resume
  ```

  See [contributor-controls.md](contributor-controls.md) for `--until`, `--reason`, and status flags.

- **Friend stops the background worker without uninstalling:** click **Quit** in the tray menu (`oxideswarm-tray`, when installed), or stop the per-user background process directly:
  - Windows USB-kit install (does not ship `oxctl.ps1`): `Stop-Process -Id (Get-Content "$env:LOCALAPPDATA\OxideSwarm-USB\run\worker.pid")` (service/manual host installs use `windows\oxctl.ps1 stop`).
  - macOS: `launchctl bootout` on the user `LaunchAgent`.
  - Linux: `systemctl --user stop oxideswarm-worker`.

- **Friend leaves the trial and removes everything cleanly:**
  - Windows: double-click `Uninstall OxideSwarm.cmd` (or run `powershell -File uninstall.ps1`).
  - macOS: double-click `Uninstall OxideSwarm.command` (or run `bash uninstall.sh`).
  - Linux: run `bash uninstall.sh`.

  Pass `-KeepKey` / `--keep-key` only if the friend plans to rejoin later with the same machine identity; omit it to remove all binaries, workspaces, ACL grants, logon autostart entries, and state.

- **Host revokes an unused invite or removes a participant immediately (or aborts the trial early):**

  ```bash
  oxideswarm invite --revoke <invite_id>
  oxideswarm members revoke <member_id>
  ```

  Revocation closes active worker and client lanes and prevents reconnection ([design 0051](../design/0051-machine-identity-and-invites.md)). To end the entire trial early, revoke all trial member IDs and stop the host master cleanly (`Ctrl+C` or `oxctl.ps1 stop`).

## Verify

Evaluate the trial against these Go/No-Go exit criteria before a wider rollout:

| Area | Pass Target | Action on Miss |
| :--- | :--- | :--- |
| **First-run join** | `>= 80%` unassisted join in `<= 10 min`; `0` unresolved install failures | File `BUG-*` for every install friction or blocker |
| **Task integrity** | `0` lost tasks, `0` duplicated executions, clean sleep/wake reassignment | File `BUG-*` with scrubbed reproduction logs |
| **Network update (`UPD-1`)** | `100%` verified upgrades succeed cleanly (`0` bricked installs, `0` duplicate workers, `0` unverified fallback on `exit 21`) | Block wider kit rollout until fixed with failing-first tests |
| **Coexistence** | `0` friends forced to uninstall early due to lag, fan noise, or battery drain | Tune default slots, pause triggers, or limits |
| **Stop & uninstall** | `100%` clean removal of files, processes, and logon entries; revoked members stay disconnected | File `BUG-*` in installer/uninstaller or revocation tests |

Verify clean exit on each uninstalled machine and on the host master:

```bash
# Host master: confirm revoked/uninstalled trial workers are no longer connected
oxideswarm workers --json
oxideswarm members list
```

Publish only an anonymized summary report (`test_runs/friend_trial_results_049.md` in the coordination hub or a scrubbed benchmark record, following [design 0059](../design/0059-first-users.md)) with zero secrets, usernames, or IP addresses.

## Troubleshooting

| Symptom | Cause | Fix |
| :--- | :--- | :--- |
| `Update OxideSwarm` exits `20` and falls back to the USB archive | Machine is offline or cannot reach GitHub Releases | Verify internet access and rerun `oxideswarm update --check`; offline fallback to the signed/verified stick archive is expected behavior when disconnected |
| `Update OxideSwarm` exits `21` and refuses to replace the binary | Missing/invalid `SHA256SUMS.sig`, checksum mismatch, attempted downgrade, or a pre-key-ceremony `v0.4.9` binary whose compiled-in verifying key is still the fail-closed placeholder (`Q109`/`Q111`) | Do not override for a signed release; verify the release tag has a valid signature matching the compiled-in verifying key, confirm the previous binary still runs (`oxideswarm --version`), and restart the worker if `Update OxideSwarm.cmd` stopped it before failing closed. For a one-time `v0.4.9` -> signed `v0.4.10`+ USB upgrade, pass `-Offline` (`install.ps1 -Update -Offline`) or `--offline` (`install.sh --update --offline`) |
| Windows SmartScreen or macOS Gatekeeper warns on launch | Unsigned release binary downloaded from the internet | Record the exact OS warning text in the Day 0 setup card; never ask a friend to disable OS protections permanently |
| Worker falls back to `--isolation off` or refuses to start | Sandbox root is on a non-NTFS volume (Windows) or lacks userns/AppContainer support | Pick a local NTFS folder (Windows) or review `oxideswarm doctor` output; record the platform limitation without elevating |
| Friend notices lag or fan spin during active work | Default slot count or CPU limit is too high for that laptop | Pause immediately (`worker pause`) or lower limits (`worker limits set local_max_cpu_pct 50` or `worker limits set no_tasks_on_battery true`; reset with `worker limits set local_max_cpu_pct none`); on Windows USB installs invoke `"$env:LOCALAPPDATA\OxideSwarm-USB\bin\oxideswarm.exe"`; see [reference.md](../reference.md) |
| Windows installer refuses custom `-InstallRoot` (`it is on the drive this kit runs from` or `refusing to rewrite the DACL of user folder`) | Custom `-InstallRoot` outside `%LOCALAPPDATA%` on the kit drive or inside `%USERPROFILE%` under `-Isolation fs` | Omit `-InstallRoot` to use default `%LOCALAPPDATA%\OxideSwarm-USB` (works even when unpacked on `C:`), or choose a dedicated folder outside `%USERPROFILE%` on a fixed NTFS/ReFS drive separate from the kit |
| Revoked friend's worker still appears briefly in `oxideswarm workers` | Host checked before the disconnect event finished propagating | Re-run `oxideswarm workers --json` after a few seconds and confirm `oxideswarm members list` shows the member revoked |
