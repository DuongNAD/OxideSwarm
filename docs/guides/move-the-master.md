# Move the master to another machine

## Short version

```text
1. On the old master:   oxideswarm handover give --state-dir <OLD_STATE_DIR>
2. On the new machine:  oxideswarm handover take <CODE> --state-dir <NEW_STATE_DIR> --listen 0.0.0.0:8088
3. Compare the 6-digit Check code on both screens, then type `y` on the old machine.
4. Wait for "Handover complete" on the new machine (the new master now runs in that terminal).
5. Leave the old machine on as a signpost until `oxideswarm handover status` has listed every worker, then run `oxideswarm handover retire`.
```

> **Windows prerequisite:** On Windows, **allow `oxideswarm.exe` for private networks** in Windows Defender Firewall before you start `oxideswarm handover take`. During step 5 of the handover, the old master dials the new machine's cluster port to prove it is reachable before committing. If Windows blocks inbound connections to `oxideswarm.exe`, the handover stops cleanly at step 5 without losing any tasks and the old master resumes serving automatically — you will see:
>
> ```text
> # On the old master (give):
> Handover aborted before commit; the old master process is resuming automatically.
> Error: Operation 'dial <NEW_IP>:18288 for handover verification' timed out after 5s
>
> # On the new Windows machine (take):
> Error: Configuration error: giver aborted before commit: Operation 'dial <NEW_IP>:18288 for handover verification' timed out after 5s
> ```

## Goal

Hand an existing OxideSwarm master — its durable queue, results, referenced blobs, enrolled member list, and cluster identity — over to another machine with two commands and zero manual file copying, while running tasks keep going and workers follow automatically.

If you instead want to start a **brand-new, empty** master on another machine, use `./switch_role.sh master` (macOS/Linux) or `windows\switch_role.cmd master` (Windows). Use `oxideswarm handover` whenever you want to keep the queue, members, pinned keys, and P2P ticket intact.

## Prerequisites

- Both machines run a release of OxideSwarm that includes `oxideswarm handover` (upgrade first, hand over second; see [reference, Install](../reference.md#install)).
- The old master uses `--state-dir <DIR>` (or `state_dir` under `[master]` in `rusty-grid.toml`). A master without `--state-dir` keeps its queue in memory only and cannot be handed over.
- The two machines can reach each other directly over a private LAN or VPN (pass `--host <IP:PORT>` when UDP broadcasts on port `8087` cannot cross the network, such as across a VPN or VLAN).
- Inbound **UDP port `8087`** and an ephemeral **TCP port** are open on the old machine during the short-code exchange, and the new machine's grid port (default `8088/tcp`) is reachable from the old machine before commit (verified in step 5).

## Steps

### 1. Start the handover on the old master machine

Run `oxideswarm handover give` as the same user that owns the master's `--state-dir`:

```bash
oxideswarm handover give --state-dir <OLD_STATE_DIR>
```

On Windows PowerShell:

```powershell
oxideswarm.exe handover give --state-dir <OLD_STATE_DIR>
```

If `state_dir` is already configured under `[master]` in `~/.oxideswarm/rusty-grid.toml`, you can omit `--state-dir`. The command prints a one-time short code and a `--host` fallback hint:

```text
Handover code: 7-tiger-lamp
On the new machine run: oxideswarm handover take 7-tiger-lamp
Fallback if broadcasts are blocked: oxideswarm handover take 7-tiger-lamp --host <OLD_IP>:<PORT>
```

Keep this terminal open. The old master keeps accepting and scheduling tasks during the initial blob sync.

### 2. Run `handover take` on the new machine

On the new machine (macOS or Linux):

```bash
oxideswarm handover take 7-tiger-lamp --state-dir <NEW_STATE_DIR> --listen 0.0.0.0:8088
```

On Windows PowerShell:

```powershell
oxideswarm.exe handover take 7-tiger-lamp --state-dir <NEW_STATE_DIR> --listen 0.0.0.0:8088
```

Notes:

- **The new master lives in this terminal.** Once `handover take` prints `Handover complete ... Starting the new master`, it stays running in the foreground as the live master; closing this terminal window stops the master. If you run the master under a background service (`systemd`, `launchd` via `packaging/macos/install_mac_daemon.sh`, or a Windows Service via `packaging/windows/install_windows_service.ps1`), pass `--no-start` so `handover take` finishes, prints the start command, and exits cleanly for your service manager to launch.
- Pass `--host <OLD_IP>:<PORT>` (from the old machine's output) if UDP `8087` broadcast discovery is blocked (VPN, VLAN, or Wi-Fi client isolation).
- Pass `--advertise-addr <REACHABLE_IP:PORT>` if `--listen` binds a wildcard address (`0.0.0.0:8088`) and you want to specify the exact address workers and the old machine should dial.
- Pass `--replace` only if `<NEW_STATE_DIR>` or `~/.oxideswarm` already holds state or keys from another cluster you want moved aside (existing files are renamed, never deleted).

### 3. Compare the 6-digit check code and confirm on the old machine

After the SPAKE2 short-code handshake (`oxs-handover-*`, single-guess burn rule), both machines print the same 6-digit check code (`Check: NNN NNN`). The old machine prints the summary and asks for confirmation before any keys or queue data leave:

```text
Hand this cluster over to "<NEW_HOST>" (<NEW_IP>)?   Check: 482 913
  12 tasks waiting, 3 running (1 of them must not run twice), 1.4 GB of files, 3 members
  The new machine gets the keys of this cluster. Continue? [y/N]
```

There is no flag to skip this question. Verify that all six digits match on both terminals, then type `y` and press Enter on the old machine.

### 4. What happens during the switch

1. **Pre-sync while running:** referenced blobs stream over an encrypted `0x04` AEAD connection into `<NEW_STATE_DIR>.incoming-<epoch>` and are verified against their BLAKE3 IDs while the old master keeps working.
2. **Clean stop and delta transfer:** `give` writes `<OLD_STATE_DIR>/handover.request` (mode `0600`, local filesystem only). The old master stops cleanly, releases `store.lock`, and waits. `give` compacts the queue, sends the snapshot, remaining blobs, `members.json`, and cluster keys (`master_noise.key`, and `cluster.secret` / `master_key.bin` when in use). The old `local-host` admin entry in `members.json` is renamed to the old host's name (with `-old-master` if taken) so it does not collide with the new host's own `local-host` entry.
3. **Reachability proof before commit:** `give` dials the new machine's cluster port and verifies it answers with the cluster's identity. If a firewall blocks the port, `give` aborts before commit and the old master automatically resumes serving with no extra command.
4. **Commit and signpost:** `give` syncs `snapshot.moved-<epoch>.bin`, writes and syncs `handover.json` (`role: "moved"`, `epoch`, `moved_to`), and writes a blocking `0xFFFF_FFFF` header into `snapshot.bin` so older binaries cannot accidentally start as master on the old directory. The old master process automatically switches into **signpost mode** on its original port (answering authenticated peers with `[oxs-moved v1 epoch=<n> to=<NEW_ADDR>]` and never running P2P, discovery beacons, or rendezvous).
5. **New master goes live:** `take` renames the incoming directory into `<NEW_STATE_DIR>`, marks `role: "active"`, and begins serving in the same process (unless `--no-start` was passed).

Workers keep running tasks in flight across the switch, reconnect to the new master immediately upon receiving the authenticated redirect (re-proving the cluster key or secret on the new address before sending any message), and update `[worker]` / `[submit]` / `[status]` in their `rusty-grid.toml` config file automatically. P2P workers continue using their unchanged ticket, and `--master auto` workers follow the new LAN beacon.

## After a restart

When either machine reboots (or after you close the terminal that ran `handover take`):

- **On the new machine:** start the master against the handed-over state directory so it resumes your queue, members, and cluster identity:
  ```bash
  oxideswarm master --state-dir <NEW_STATE_DIR> --listen 0.0.0.0:8088
  ```
  On Windows PowerShell:
  ```powershell
  oxideswarm.exe master --state-dir <NEW_STATE_DIR> --listen 0.0.0.0:8088
  ```
  Once `state_dir` is saved under `[master]` in `~/.oxideswarm/rusty-grid.toml` (`BUG-184`), a plain `oxideswarm master` (or `oxideswarm.exe master`) picks up the handed-over directory automatically — without `--state-dir` or `[master].state_dir`, a plain `oxideswarm master` starts an empty in-memory master.
- **On the old machine:** starting the master against `<OLD_STATE_DIR>` (`oxideswarm master --state-dir <OLD_STATE_DIR> --listen 0.0.0.0:8088`, or plain `oxideswarm master` when `state_dir` is in `rusty-grid.toml`) sees `handover.json` (`role: moved`) and **automatically starts the signpost instead of a second master**, so existing autostart entries keep pointing late-returning workers to the new machine until you run `handover retire`.

## Check progress and retire the old machine

### Inspect status and seen workers

On either machine:

```bash
oxideswarm handover status --state-dir <STATE_DIR>
oxideswarm handover status --state-dir <STATE_DIR> --json
```

On the moved old machine, `handover status` lists which known worker IDs have contacted the signpost and been redirected (`handover_seen.json`).

### Retire the old machine once all workers have moved

**How long must the old machine stay on?** Keep the old machine running its signpost until `oxideswarm handover status --state-dir <OLD_STATE_DIR>` has listed every worker in your cluster. Any worker that was powered off during the move and comes back after you stop or retire the signpost will find nobody at the old address and must be pointed to the new master manually (`--master <NEW_IP>:8088` or its `rusty-grid.toml`).

Until you retire the old machine, **both machines hold the cluster keys** (`cluster.secret`, `master_noise.key`, `master_key.bin`) and a backup `snapshot.moved-<epoch>.bin` (see [SECURITY.md](../SECURITY.md)). Once every worker and client has moved, stop the signpost on the old machine and run:

```bash
oxideswarm handover retire --state-dir <OLD_STATE_DIR>
```

After confirmation, `handover retire` deletes the cluster's keys, `members.json`, snapshots, journal, cache, and blobs from the old machine while keeping its own `node.key` so it can continue as a normal enrolled worker or client.

### Move an older release (such as 0.5.1)

A cluster running an older release can still be moved with the new binary:

1. Stop the old master cleanly (`Ctrl+C` or stop its service).
2. Run `oxideswarm handover give --state-dir <OLD_STATE_DIR>` using the new binary on the old machine and `oxideswarm handover take <CODE>` on the new machine.

Older `0.5.1` workers that dial the signpost print the human-readable sentence (`This master moved to <NEW_ADDR>. Start this machine with --master <NEW_ADDR>.`) and stay alive until restarted with the new `--master` address (or they follow automatically if using `--p2p`).

### Move back later

Handing the cluster back to the original machine uses the exact same two commands in reverse (`give` on the current master, `take` on the original machine, with `--replace` if old files remain). The handover epoch increments (`epoch + 1`), and workers reject any stale master announcing a lower epoch.

## Recovery commands

- **Cancel before commit:** if a handover is interrupted before commit, run `oxideswarm handover cancel --state-dir <STATE_DIR>` on either side to remove `handover.request` or `.incoming-<epoch>` staging directories. Once `handover.json` is committed (`role: moved`), `cancel` refuses and points to `retire`.
- **Old machine lost right after commit:** if the connection dropped at step 7 after the old machine committed, `take` polls the old port automatically. If the old machine is unreachable, run `oxideswarm handover take --finish --state-dir <NEW_STATE_DIR>`. It queries the old port first: if the signpost confirms `moved` at the staged epoch it finishes without asking; if a live master still answers it refuses; if nothing answers it asks for confirmation before promoting the staged directory.

## Verify

On the new master or an enrolled client machine:

```bash
oxideswarm status --master <NEW_IP>:8088
oxideswarm workers --master <NEW_IP>:8088
oxideswarm submit --master <NEW_IP>:8088 --wait -- echo moved-ok
```

Expected output: every worker is registered on the new master, previously finished task results remain queryable with `oxideswarm result <TASK_ID>`, and `submit --wait` prints `moved-ok`.

### Recorded verification runs

#### Automated full-lifecycle test (`tests/handover_e2e.rs` and `crates/cli/tests/hand2_live_handover_e2e.rs`)

End-to-end handover verification with the real `oxideswarm` binary — covering a finished task with input and output blobs, a queued task with an input blob, a live `--max-retries 0` running task executing once across handover, an enrolled OXS-AUTH v3 client member (pinned `master_key`, no `cluster.secret`) transparently following the signpost and rewriting its config, `local-host` admin collision rename, `handover status --json` (`seen_workers`), both new-binary `handover.json` and old-binary `0xFFFF_FFFF` snapshot header refusals, epoch-2 move back, `handover retire` preserving `node.key`, the `0.5.1` human-readable signpost sentence, unauthenticated refusal, `handover cancel`, step-5 closed-port rollback, and CLI flag transfer (`--auth members --p2p`) — passed on Windows 11 (`x86_64`) on **2027-01-02** (`handover_e2e` 2/2 PASS, epoch-1 worker re-registration in `1.05 s`; `hand2_live_handover_e2e` 3/3 PASS, commit pause `73 ms`).

#### Real two-machine handover trial — Part A (pre-commit Windows firewall rollback, 2027-01-02)

Run on **2027-01-02** (`14:36`–`14:52 UTC`) across two physical machines on one private LAN with isolated temporary `OXIDESWARM_HOME` directories, ports `18280`/`18288`/`18289`, and an unpermitted Windows binary (no Windows Defender Firewall rule added):

| Field | Value |
|---|---|
| Old master (`give`) | macOS (`aarch64`, Apple Silicon), `--auth members --listen 0.0.0.0:18288 --web-ui-addr 127.0.0.1:18280 --discovery-port 18289 --state-dir <TEMP_STATE>` (commit `7b0ba05d`, master fingerprint `6c97-b018-3c76-3c16`). |
| New machine (`take`) | Windows 11 (`x86_64`), freshly built `oxideswarm.exe` (commit `d8e584a1`, no prior firewall rule), running `oxideswarm.exe handover take <CODE> --state-dir <TEMP_STATE> --listen 0.0.0.0:18288` with **no `--host` flag**. |
| Workers & workload | 2 connected workers (macOS worker over TCP/LAN + Windows worker enrolled via `invite --code` / `join --code` over LAN UDP `8087`, connected via Direct P2P QUIC `~4.4–6.4 ms`), 3 enrolled members, **200 completed small tasks** (`150` macOS + `50` Windows) plus a live **120 s task** (`0e502d94-9783-44fc-880a-44c0c33be016`, `--timeout-secs 300`, running `14:50:02Z`–`14:52:02Z`). |

Observed results:

1. **LAN short-code discovery worked with zero `--host` flags:** both `join --code` and `handover take <CODE>` found the macOS host on the first UDP `8087` query and produced matching 6-digit check codes (`Check: 650 318` in Pass 1; `Check: 199 159` in Pass 2).
2. **Clean step-5 abort on blocked Windows port:** after confirmation (`y`), the macOS master stopped cleanly at `14:51:35.934Z` (holding the live 120 s task under `hold_secs=30` while the macOS worker logged `[oxs-moving v1]` and kept its child process alive). Windows silently dropped inbound TCP `18288` (no visible Windows Firewall dialog appeared), and both machines exited `1` at `14:51:41Z`:
   - Old master (`give`): `Handover aborted before commit; the old master process is resuming automatically.` / `Error: Operation 'dial <NEW_IP>:18288 for handover verification' timed out after 5s`
   - New machine (`take`): `Error: Configuration error: giver aborted before commit: Operation 'dial <NEW_IP>:18288 for handover verification' timed out after 5s`
3. **Automatic recovery with zero lost tasks:** the same macOS master process automatically resumed at `14:51:41.610Z` (`epoch=0`, `role=active`, `moved_to=[]`, `members=3`), both workers reconnected automatically within `~2–7.6 s`, the live 120 s task stayed `Running` across the entire abort and completed at `14:52:02Z` (`Exit Code: 0`, `Execution Time: 120019ms`, stdout `live-task-survived-abort`), post-rollback tasks succeeded on both macOS and Windows, and the Windows taker directory contained zero leftover `state/` or `.incoming-*` directories (no second master). *(Note: in an earlier Pass 1 at `14:44:07Z`–`14:44:53Z`, the initial sleep task was submitted without `--timeout-secs` and hit the 60 s default timeout before `y` was pressed; Pass 2 repeated the trial with `--timeout-secs 300` so the 120 s task was actively running across the step-5 abort.)*
4. **Part B (full two-machine commit into Windows with Windows Firewall enabled):** awaits an owner-approved Windows Defender Firewall allow rule for `oxideswarm.exe` on Private networks.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `give` refuses with no `--state-dir` | The master was started without durable state on disk | Restart the master with `--state-dir <DIR>`, or start a fresh empty master on the new host with `switch_role` |
| `take` cannot find the old machine over UDP `8087` | Broadcasts are blocked across a VPN, VLAN, or Wi-Fi isolation | Re-run `take` with the `--host <OLD_IP>:<PORT>` hint printed by `give` |
| `give` exits with `the code was used by someone who did not know it; nothing was shared; make a new code` | Wrong short code, timeout, or early disconnect after SPAKE2 started (single-guess burn rule) | Run `oxideswarm handover give` again for a fresh code |
| `give` fails at step 5 and old master resumes | Firewall blocked inbound traffic to the new machine's cluster port (`--listen` / `--advertise-addr`) | Open the new machine's cluster port on your LAN/VPN firewall or pass a reachable `--advertise-addr`, then run `give` and `take` again |
| `take` refuses an existing state directory or cluster keys | The destination already holds state or keys from another cluster | Use a fresh `--state-dir`, or pass `--replace` to rename the previous directory/keys aside without deleting them |
| `take` refuses because `node.key` is in `revoked_keys` | The destination machine was previously revoked from this cluster | Remove the revocation or choose a non-revoked destination host before retrying |
| Worker logs `Refusing stale master at epoch ...` | A backup of an older master directory was started after a higher-epoch handover | Stop the stale master; only run the master at the latest epoch |
