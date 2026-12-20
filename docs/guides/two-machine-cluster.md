# Run a macOS machine and a Windows machine as one cluster

## Goal

A Mac (master and GPU worker) and a Windows PC (CPU worker) form one OxideSwarm cluster, and
`oxideswarm doctor` passes every check. The same steps work with the roles swapped, or with Linux
on either side.

## Prerequisites

- On both machines: OxideSwarm `v0.4.10` installed from the pinned release via `scripts/install.sh` (macOS/Linux) or `scripts/install.ps1` (Windows) — step 2 below. You do not need a Rust toolchain or a repository checkout unless you choose to build from source.
- On Windows: [Git for Windows](https://git-scm.com/download/win) (optional). When installed, shell tasks run under its `sh`, as they do on macOS; without it they fall back to `cmd.exe`.
- A network path between the machines (step 1).
- To copy a join token or secret with `scp`: Remote Login enabled on the Mac (System Settings > General >
  Sharing > Remote Login). A USB stick or spoken LAN pairing code ([add-a-machine.md](add-a-machine.md)) works as well.

## Steps

### 1. Connect the machines

| Link | Use it when | Setup |
|---|---|---|
| Same Wi-Fi or router | default | Nothing. It fails when the network keeps clients apart (guest Wi-Fi, many offices and cafés). |
| Ethernet cable | lower, steadier latency | The Mac needs a USB-C to Ethernet adapter. Plug both machines into the router, or cable them directly and give each a static address on a subnet the Wi-Fi does not use, for example `10.99.0.1` (Mac) and `10.99.0.2` (Windows), mask `255.255.255.0`, no router or gateway, so Internet traffic stays on Wi-Fi. |
| Different networks | the machines are in different places | P2P through the master's ticket (step 3, second command). |

A plain USB-C to USB-C cable between two laptops gives no network link: both ends are USB hosts,
and IP over a cable needs Thunderbolt or USB4 on both sides.

### 2. Install OxideSwarm (`v0.4.10`)

Use the pinned per-user install scripts (no `sudo` or Administrator elevation, no background service; verifies `SHA256SUMS` before unpacking and `gh attestation verify` when `gh` is authenticated).

On the Mac (Terminal; `--gpu` installs the `wgpu` build so the Mac takes GPU tasks):

```bash
curl -fsSLO https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.sh
bash install.sh --version 0.4.10 --gpu
export PATH="$HOME/.local/bin:$PATH"
oxideswarm --version
```

On Windows (PowerShell; add `-Gpu` too if the Windows GPU should take GPU tasks):

```powershell
Invoke-WebRequest -UseBasicParsing -Uri https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.ps1 -OutFile install.ps1
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Version 0.4.10
$env:PATH = "$env:LOCALAPPDATA\OxideSwarm\bin;$env:PATH"
oxideswarm --version
```

Expected on both machines: `rusty-grid 0.4.10`.

> **Building from source instead (optional):** with Rust 1.96 or later in a checkout of the same commit, run `cargo build --release --bin oxideswarm --features gpu-wgpu` on the Mac and `cargo build --release --bin oxideswarm` on Windows, then put `target/release` on `PATH` (or use `./switch_role.sh` and `.\windows\switch_role.cmd`).

### 3. Start the master and local worker on the Mac

On the Mac (two terminals, or use `./switch_role.sh master` from a repository checkout):

```bash
# Terminal 1: master on LAN (first start creates ~/.oxideswarm/cluster.secret)
oxideswarm master --listen 0.0.0.0:8088
```

```bash
# Terminal 2: local GPU worker + find the Mac's LAN address
oxideswarm worker --master 127.0.0.1:8088 --isolation fs
ipconfig getifaddr en0
```

The master listens on `0.0.0.0:8088`, keeps the dashboard on `127.0.0.1:8080`, and on its first start creates `~/.oxideswarm/cluster.secret`. The `ipconfig` command prints the Mac's Wi-Fi address, `<MAC_IP>` below; on a direct cable use the static address from step 1. If macOS asks whether `oxideswarm` may accept incoming connections, allow it.

Machines on different networks: start the master with `oxideswarm master --listen 0.0.0.0:8088 --p2p --p2p-ticket-file ~/.oxideswarm/master_ticket.txt` instead, and pass `--p2p-ticket-file ~/.oxideswarm/master_ticket.txt` when creating a join token or invite ([reference, machines on other networks](../reference.md#machines-on-other-networks-p2p)); then continue with step 6.

### 4. Join Windows with one token (or copy the cluster secret)

Fastest: create a join token on the Mac and pipe it into `oxideswarm join` on Windows (or use a spoken LAN pairing code via `oxideswarm invite --code` and `oxideswarm join --code`, [add-a-machine.md](add-a-machine.md)). The token carries the cluster secret and the Mac's address, so it replaces this step and the `--master` address in step 5. It is as sensitive as the secret: move it by USB stick or `scp`, never through chat, e-mail or a cloud-synced folder, and never as a command line argument (`join` refuses that).

On the Mac:

```bash
oxideswarm secret join-token --master <MAC_IP>:8088 > ~/join.token
```

On Windows (PowerShell; the token goes in on standard input):

```powershell
scp <USER>@<MAC_IP>:join.token "$env:TEMP\join.token"
Get-Content "$env:TEMP\join.token" | oxideswarm join
Remove-Item "$env:TEMP\join.token"
```

`join` saves the secret in `%USERPROFILE%\.oxideswarm\cluster.secret` (owner-only), the address in `%USERPROFILE%\.oxideswarm\rusty-grid.toml`, and runs the doctor checks against the Mac (no worker is expected yet). Delete `~/join.token` on the Mac too. Then go to step 5; `oxideswarm worker` uses the saved master address automatically. If this machine already has a different secret, `join` refuses until you add `--replace-secret`; if its `rusty-grid.toml` already names another master, until you add `--replace-master` (the file is edited in place and a private backup is kept). Instead of a file you can run `oxideswarm join` alone and paste the token at the prompt; it is not shown. A terminal cuts a pasted line at about 1024 bytes on macOS, so a long token (one with a P2P ticket) can arrive truncated: `join` then refuses it (nothing is written) and you pipe it instead, `pbpaste | oxideswarm join` or, on Windows, `Get-Clipboard | oxideswarm join`. If `OXIDESWARM_SECRET`, `OXIDESWARM_SECRET_FILE` or a `secret` key of `rusty-grid.toml` sets a different secret, `join` refuses and names it, because it would override the secret the token installs.

By hand instead, copy the secret file. Copy `~/.oxideswarm/cluster.secret` from the Mac to `%USERPROFILE%\.oxideswarm\cluster.secret` on
Windows, by USB stick or, on Windows (PowerShell):

```powershell
New-Item -ItemType Directory -Force "$env:USERPROFILE\.oxideswarm" | Out-Null
scp <USER>@<MAC_IP>:.oxideswarm/cluster.secret "$env:USERPROFILE\.oxideswarm\cluster.secret"
```

Never send the secret through chat, e-mail or a cloud-synced folder ([SECURITY.md](../SECURITY.md)).

### 5. Start the worker on Windows

On Windows (PowerShell):

```powershell
oxideswarm worker --isolation fs --no-gpu --tag laptop
```

(If you copied `cluster.secret` by hand instead of running `oxideswarm join`, pass `--master <MAC_IP>:8088` as well. From a source checkout, `.\windows\switch_role.cmd worker <MAC_IP>:8088 --no-gpu --tag laptop` runs it in the background.)

- The worker connects out to the master, so Windows needs no inbound firewall rule.
- `--isolation fs` confines each task inside a per-task Windows AppContainer (requires a private local NTFS sandbox directory; omit or pass `--isolation off` only if your host lacks AppContainer support).
- `--no-gpu` keeps GPU tasks on the Mac, so `submit --gpu` always means "run on the Mac". Leave it
  out to let a Windows GPU take GPU tasks as well.
- `--tag laptop` is optional: it lets `submit --require-tag laptop` select this machine.

### 6. Send work

On the Mac:

```bash
# Only on the Windows worker
oxideswarm submit --os windows --wait --command cmd -- /C ver
# A local script, shipped with the task, run on the Mac. Prefer --script-file to
# quoting a multi-line script on the command line (PowerShell 5.1 and cmd.exe mangle quotes)
oxideswarm submit --type shell --os macos --interpreter python3 --script-file job.py --wait
# Local input data as standard input
oxideswarm submit --os macos --stdin-file data.txt --wait --command wc -- -l
# A 2048 x 2048 GEMM on the Mac's GPU, checked against the CPU
oxideswarm submit --type gpu --matrix-dim 2048 --wait
# One text file split across both machines
oxideswarm mapreduce --input big.txt --mapper word_count --reducer sum --chunks 8
```

A task runs wherever its program exists: without `--os` or `--worker`, use only commands both
machines have. On Windows the Python launcher is usually `python` or `py`, not `python3`.
`submit --wait` prints the worker that ran the task.

## Verify

On the Mac:

```bash
oxideswarm doctor --expect-workers 2
```

Expected: both workers listed (`macos/aarch64` with the Mac's GPU, `windows/x86_64`), every check
`PASS`, exit code 0. The report looks like this (recorded on one Windows host running two workers,
so both say `windows/x86_64`; current `v0.4.10` output also includes a `OxideSwarm doctor: master ...` header, `ISO` and `LINK` columns, `[iso:fs]` on `C4` when `--isolation fs` is active, and checks `C7 Links` and `C8 Blob throughput`):

```text
Workers (2 connected, 2 registered)
  NAME                 ID        OS/ARCH          CORES    RAM MB  GPU                          STATE      TAGS
  live-cpu             d483e4d4  windows/x86_64      20     48941  none                         connected
  live-gpu             a23a24e5  windows/x86_64      20     48941  NVIDIA GeForce RTX 5060 Ti   connected  desk

Checks
  PASS  C1 Connect                                 connected and authenticated in 1 ms
  PASS  C2 Workers                                 2 connected (at least 2 expected)
  PASS  C3 In-process probe   live-cpu             completed in 0 ms
  PASS  C4 Process probe      live-cpu             started a process and read its output in 17 ms
  PASS  C3 In-process probe   live-gpu             completed in 0 ms
  PASS  C4 Process probe      live-gpu             started a process and read its output in 17 ms
  PASS  C5 GPU probe          live-gpu             1024x1024 GEMM verified in 14 ms, 153.4 GFLOP/s on NVIDIA GeForce RTX 5060 Ti
  PASS  C6 Spread                                  8 tasks of 500 ms finished in 543 ms on 2 worker(s): live-cpu 4, live-gpu 4

Summary: 8 passed, 0 warnings, 0 failed, 0 skipped
```

The GFLOP/s figure comes from the task's reported execution time at a small matrix size: a rough
figure, not the GPU's peak (`--gpu-dim 2048` gives a better one). What each check proves:

| Check | Proves |
|---|---|
| C1 Connect | the master is reachable and accepts this machine's secret |
| C2 Workers | both workers are registered and connected |
| C3 In-process probe | each worker receives tasks pinned to it and reports results |
| C4 Process probe | each worker starts processes on its OS and returns their output |
| C5 GPU probe | each GPU worker multiplies matrices and the result passes the CPU check |
| C6 Spread | unpinned work is shared between the workers |
| C7 Links | whether each worker reaches the master directly (TCP/direct QUIC) or through a relay |
| C8 Blob throughput | upload and worker fetch speed for an 8 MiB payload (`--skip-throughput` skips it) |

`doctor --json` prints the same report as JSON. A MacBook Air has no fan: long jobs slow down as it
warms up, and that is expected.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| C1 fails with `Authentication required` or `Authentication failed` (exit code 6) | This machine has no copy of the secret, or a different one | Repeat step 4, restart the worker |
| C1 fails: connection refused or timed out | Master not listening on the LAN, wrong port, macOS firewall, client isolation | Start the master with `oxideswarm master --listen 0.0.0.0:8088`; use port 8088, never 8080; allow incoming connections on the Mac; try Ethernet |
| C2 fails: 1 connected, 2 expected | The Windows worker did not register | Check the Windows worker terminal output (or `%USERPROFILE%\.oxideswarm\run` if started with `switch_role.cmd`) |
| C3 fails: "ran on worker ... instead" | The master is older than the client | Install the same release version (`0.4.10`) everywhere; upgrade and restart the master first |
| C5 fails: `GPU unavailable` | Binary installed without `--gpu` (`gpu-wgpu`), or a driver problem | Re-run the installer with `--gpu` (`-Gpu` on Windows); the worker log must show `GPU compute enabled on ...` |
| Worker refuses sandbox folder on another Windows drive (`another account (Authenticated Users) can delete or re-permission`) | Non-system Windows volumes often grant `Authenticated Users` modify rights at the drive root | Use the default `%LOCALAPPDATA%` / `C:` sandbox directory, or pass `--sandbox-base-dir` pointing to a private directory on an NTFS volume whose root is not writable by unprivileged accounts |
| `mapreduce` or `sh`-based shell task fails on Windows under `--isolation fs` (`Cannot run 'sh' with --isolation fs: program '...' lies outside the task sandbox, worker toolchain directories, and system directories readable by AppContainers`) | Git for Windows is installed outside `C:\Program Files` (for example `E:\Git\bin\sh.exe`), so the Windows AppContainer cannot read it by default | Pass `--isolation-read-dir <GIT_DIR>` (for example `--isolation-read-dir E:\Git`) when starting `oxideswarm worker`, or use `--isolation off` on trusted machines |
| C6 warns: all tasks ran on one worker | The other worker is busy, above the master's CPU limit (85 % by default), or kept free for GPU work | Run again when idle; on a busy laptop this is expected |
| `--master auto` finds nothing | UDP broadcast does not cross the link (client isolation, direct cable, VPN) | Use `<MAC_IP>:8088` |
| `submit` warns that no connected worker matches | The constraint names an OS, tag or worker that is not connected | The task waits in the queue; start that worker or fix the constraint |
