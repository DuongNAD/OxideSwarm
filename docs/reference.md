# OxideSwarm reference

The reference material behind the [README](../README.md): install details, a two-machine walk-through,
measured results, how the grid works, cluster set-up and troubleshooting, platform support, limits,
security in short, the Agent Mesh, the command line (every flag, port and environment variable) and
development. Ports, environment variables and CLI flags are listed here and nowhere else (rule 5 of the
writing standard in [docs/README.md](README.md#writing-standard)).

## Contents

- [Install](#install) and [Build from source](#build-from-source)
- [Offload `cargo test` to a second machine](#offload-cargo-test-to-a-second-machine)
- [Measured](#measured)
- [How it works](#how-it-works)
- [Set up a cluster](#set-up-a-cluster): [start the master](#start-the-master-and-share-the-secret),
  [connect workers](#connect-workers), [machines on other networks](#machines-on-other-networks-p2p),
  [troubleshooting](#troubleshooting)
- [Platform support](#platform-support)
- [Status and limits](#status-and-limits)
- [Security](#security)
- [Agent Mesh (`agent-mesh`)](#agent-mesh-agent-mesh)
- [Command line reference](#command-line-reference): [common commands](#common-commands),
  [complete flag reference](#complete-flag-reference), [network port topology](#network-port-topology),
  [environment variables](#environment-variables), [workflow modes](#workflow-modes-ox-mode)
- [Development](#development): [repository layout](#repository-layout),
  [generative 3D and auto-rigging](#generative-3d-and-auto-rigging-3d-feature),
  [tests and verification](#tests-and-verification)

## Install

Use the two-step installer scripts (`scripts/install.sh` on macOS/Linux, `scripts/install.ps1` on
Windows), download the archives by hand from the
[Releases page](https://github.com/DuongNAD/OxideSwarm/releases) (the latest is `v0.5.1`), or
[build from source](#build-from-source).

`scripts/install.sh` (bash 3.2 compatible) and `scripts/install.ps1` (Windows PowerShell) install
`oxideswarm`, `rusty-grid`, and `ox-mode` for the current user only (no `sudo` or elevation, no
service setup, no daemon start, and no edits to `~/.oxideswarm` / `%USERPROFILE%\.oxideswarm`):

```bash
# macOS / Linux (defaults: --version 0.5.1, --dir "$HOME/.local/bin")
curl -fsSLO https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.sh
bash install.sh [--version <VERSION>] [--dir <DIR>] [--gpu] [--dry-run]
```

```powershell
# Windows (defaults: --version 0.5.1, --dir "$env:LOCALAPPDATA\OxideSwarm\bin")
Invoke-WebRequest -UseBasicParsing -Uri https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.ps1 -OutFile install.ps1
powershell -ExecutionPolicy Bypass -File .\install.ps1 [--version <VERSION>] [--dir <DIR>] [--gpu] [--dry-run]
# PowerShell flag names (-Version, -Dir, -Gpu, -DryRun, -Help) are also accepted.
```

Both scripts verify `SHA256SUMS` before unpacking, run `gh attestation verify` against
`DuongNAD/OxideSwarm/.github/workflows/release.yml` (`refs/tags/v<VERSION>`) when `gh` is on `PATH`
and authenticated (if `gh` is absent or not logged in, they print a notice or warning and continue
after `SHA256SUMS` verification; if `gh` is authenticated and attestation fails, they fail closed),
and atomically replace existing binaries in `--dir`. `--dry-run` prints the resolved target, URLs,
and destination without downloading or writing files; unsupported OS/architecture pairs fail with
both names printed. When no `--version` is given and the default version is not published yet (`master`
names a release before its archives exist), the scripts say so and install the latest published release
instead; a version you name is never replaced. `OXIDESWARM_DOWNLOAD_BASE` overrides the download base URL (default
`https://github.com/DuongNAD/OxideSwarm/releases/download`). On macOS (Darwin `27.2.0`), binaries
fetched by `scripts/install.sh` via `curl` carry `com.apple.provenance` only and no
`com.apple.quarantine` flag, so `xattr -dr com.apple.quarantine` applies to browser downloads only.
On Windows 11, files fetched by `scripts/install.ps1` via `Invoke-WebRequest` carry `:$DATA` only
and no `Zone.Identifier` (Mark-of-the-Web) stream, so SmartScreen does not prompt; `Unblock-File`
applies to browser-downloaded archives or scripts.

For manual downloads, each release carries one archive per system, `oxideswarm-<version>-<target>.tar.gz` (Linux, macOS) or
`.zip` (Windows), and a `-gpu` variant built with `--features gpu-wgpu` for a worker whose GPU should
do work. Targets: `x86_64-unknown-linux-gnu` (built on Ubuntu 22.04, needs glibc 2.35 or newer), `aarch64-apple-darwin`, `x86_64-apple-darwin`,
`x86_64-pc-windows-msvc`. An archive holds `oxideswarm`, `rusty-grid`, `ox-mode`, the licences and the
installer scripts for that system under `scripts/`. `SHA256SUMS` lists every archive.

```bash
# macOS / Linux: verify, unpack, put the binaries on PATH (the file names below are an example)
shasum -a 256 -c SHA256SUMS --ignore-missing      # Linux: sha256sum -c SHA256SUMS --ignore-missing
gh attestation verify oxideswarm-0.5.1-aarch64-apple-darwin.tar.gz --repo DuongNAD/OxideSwarm   # build provenance, see below
tar -xzf oxideswarm-0.5.1-aarch64-apple-darwin.tar.gz
# The binaries are not signed or notarized: a browser download is quarantined and Gatekeeper refuses to run it.
xattr -dr com.apple.quarantine oxideswarm-0.5.1-aarch64-apple-darwin      # macOS only
sudo install -m 755 oxideswarm-0.5.1-aarch64-apple-darwin/{oxideswarm,rusty-grid,ox-mode} /usr/local/bin/
oxideswarm --help
```

```powershell
# Windows: compare the hash with the SHA256SUMS line, unblock a browser download, unpack, add to PATH
(Get-FileHash .\oxideswarm-0.5.1-x86_64-pc-windows-msvc.zip -Algorithm SHA256).Hash
gh attestation verify .\oxideswarm-0.5.1-x86_64-pc-windows-msvc.zip --repo DuongNAD/OxideSwarm
Unblock-File -Path .\oxideswarm-0.5.1-x86_64-pc-windows-msvc.zip
Expand-Archive .\oxideswarm-0.5.1-x86_64-pc-windows-msvc.zip -DestinationPath C:\oxideswarm
$user = [Environment]::GetEnvironmentVariable('Path', 'User')
[Environment]::SetEnvironmentVariable('Path', "$user;C:\oxideswarm\oxideswarm-0.5.1-x86_64-pc-windows-msvc", 'User')   # then open a new terminal
```

`gh attestation verify <ARCHIVE> --repo DuongNAD/OxideSwarm` ([GitHub CLI](https://cli.github.com/)) checks the
archive's signed build provenance. When it accepts, this exact archive was built on GitHub's runners by a
workflow of this repository; the output names that workflow and the git ref it ran on, and `--format json`
adds the commit (`sourceRepositoryDigest`). It does not prove that the source at that commit is safe or
free of bugs. An archive with one changed byte is refused. Manual and pull request runs of `release.yml` attest their archives too, so to accept only a
release build add `--signer-workflow DuongNAD/OxideSwarm/.github/workflows/release.yml --source-ref refs/tags/<TAG>`.
Releases up to `v0.4.3` were published before this check was added (LV-5): they have no attestation and
are refused, so check those with `SHA256SUMS` only.

Then continue with the [Quick start](../README.md#quick-start) or [Set up a cluster](#set-up-a-cluster). The background-service installers in
`scripts/` (`install_mac_daemon.sh --bin <PATH>`, `install_windows_service.ps1`) take the unpacked `rusty-grid` binary.

### Build from source

Requires **Rust 1.96 or newer** (workspace MSRV in `Cargo.toml`, `Q119`).

```bash
cargo build --release --bin oxideswarm --bin rusty-grid     # the two names are the same program
# Add --features gpu-wgpu on a machine whose GPU should do work (Apple Silicon Mac, Windows GPU PC);
# without it the worker cannot use the GPU and advertises none:
cargo build --release --bin oxideswarm --features gpu-wgpu
```

## Offload `cargo test` to a second machine

Two machines on one network: on **A** you edit code (with or without a coding agent), **B** has Rust
installed and does the work. Neither machine has to build OxideSwarm.

1. **Install** the release archive for each system on both machines ([Install](#install)).
2. **Start the master on A.** The first start creates `~/.oxideswarm/cluster.secret`:

   ```bash
   oxideswarm master --listen 0.0.0.0:8088
   ```

3. **Join B with one token** ([design 0048](design/0048-join-token.md)). The token carries the
   secret: move it over a channel you trust (never chat or e-mail), and pipe it in rather than
   typing it as an argument:

   ```bash
   oxideswarm secret join-token --master <A_IP>:8088 > join.token   # on A
   oxideswarm join < join.token                                     # on B: saves the secret and the address, runs the doctor checks
   oxideswarm worker --workspaces                                   # on B
   ```

4. **Check from A** that B offers workspaces and Cargo: in `oxideswarm workers --json`, B's `tags`
   include `feat:workspaces` and `tool:cargo`.
5. **Offload** from the root of a Rust project on A:

   ```bash
   oxideswarm submit --workspace myproject --require-tool cargo --wait -- cargo test
   ```

   The first run sends every file that `.gitignore` does not exclude and builds from scratch. Run it
   again: only changed files travel, and B reuses its `target/` directory.

To set up several machines, build an encrypted USB setup kit with `oxideswarm usb create`
(kit format v1: `invite.oxs` + `kit.json` with per-machine identity and `oxideswarm invite --revoke`):
see [docs/guides/add-a-machine.md](guides/add-a-machine.md) and [packaging/usb/README.md](../packaging/usb/README.md).
The stick installs, verifies `SHA256SUMS`, joins and starts the worker with one double-click on
macOS and Windows, or `bash install.sh` on Linux. With the master's P2P ticket, it also works on
school or office Wi-Fi where the machines cannot reach each other. The kit scripts are in the
repository and install release `0.3.0` or newer.

A coding agent does step 5 through `oxideswarm mcp` ([guides/mcp-client-setup.md](guides/mcp-client-setup.md)):
its `submit` tool takes the same `workspace` and `tools` fields. The full walk-through, with the
expected output, the MCP calls and troubleshooting, is
[guides/offload-cargo-test.md](guides/offload-cargo-test.md), and measured times are in
[benchmarks/grid/README.md](../benchmarks/grid/README.md).

## Measured

| What | Result | Record |
|---|---|---|
| `cargo test -p rusty_grid_core --lib` offloaded from a Mac to a Windows laptop, by hand | **210.7 s** on the first run, **6.9 s** on the second (249 tests, `target/` reused) | [offload guide](guides/offload-cargo-test.md#recorded-two-machine-run) |
| The same over MCP, as a coding agent calls it | 207.4 s, then **6.6 s** | [offload guide](guides/offload-cargo-test.md#recorded-two-machine-run) |
| The same offload, scripted, median of 3 fresh workspaces | 209.6 s cold, **7.6 s** warm | [benchmarks, (c)](../benchmarks/grid/README.md) |
| Repeated upload of a 500-file, 16 MB tree, on loopback | 0 of 501 blobs sent again; one changed file sends 2 blobs | [benchmarks, (b)](../benchmarks/grid/README.md) |
| `submit --wait` of an empty task, whole CLI process, 1 worker, on loopback, p50 | 6.3 ms on Linux (arm64 VM), 26 ms on macOS (under load), 69 ms on Windows | [benchmarks, (a)](../benchmarks/grid/README.md) |
| 100, 500 and 1000 simulated workers against one master (`SCALE-1`, 3 runs each on loopback, 10 to 20 submitters) | **160.2**, **375.2** and **419.7 tasks/s**; burst submit-to-assign p50 **31.1**, **17.1** and **17.4 ms**; 1000-worker reconnect in **641.5 ms**; steady master RSS **25.7** to **87.6 MiB** (`507` to `845 MiB` peak during `100 x 10 MiB` blob fan-out) | [benchmarks, (d)](../benchmarks/grid/README.md) · [100w](../benchmarks/grid/results/2026-11-14-scale1-windows-amd64-100w.json) · [500w](../benchmarks/grid/results/2026-11-14-scale1-windows-amd64-500w.json) · [1000w](../benchmarks/grid/results/2026-11-14-scale1-windows-amd64-1000w.json) |

Each number links to the dated record of its run. The first two rows come from a run by hand, and
the others from `benchmarks/grid/bench_grid.py` and `benchmarks/grid/scale_harness.py`. Each record states its machines, its load and its
limits.

## How it works

```mermaid
flowchart LR
    subgraph clients["You and your agents"]
        CLI["oxideswarm submit / status / doctor"]
        MCP["oxideswarm mcp<br/>(Claude Code, Codex, Cursor)"]
    end
    M["Master<br/>queue, scheduler, blob store<br/>TCP :8088 · dashboard :8080"]
    W1["Worker<br/>macOS"]
    W2["Worker<br/>Windows"]
    W3["Worker<br/>Linux"]
    CLI -- "authenticated, encrypted" --> M
    MCP --> M
    W1 -- "outbound TCP or iroh QUIC" --> M
    W2 --> M
    W3 --> M
```

- **Master.** One master holds the task queue.
  - A task goes from submitted to queued, scheduled and running, and ends completed, failed or
    cancelled. A failed attempt with retries left waits in retrying, then goes back to queued.
  - The master places each task on a worker that fits it: OS, architecture, tags, GPU, tools such
    as `cargo`, a workspace, and free slots.
  - When a worker is lost, its tasks are requeued and run elsewhere (`run_chaos_test.sh` checks
    this).
  - With `--state-dir`, the queue is kept in a journal, so a master restart loses no tasks
    ([design 0046](design/0046-master-durability.md)).
- **Workers.** Workers connect out to the master, so they need no open port. A worker runs tasks as
  its own OS user, with a timeout, bounded output and the whole process tree killed at the end. With
  `--isolation fs`, a task can write only its own sandbox and cannot read the cluster secret
  ([design 0033](design/0033-os-level-task-isolation.md)). With `--workspaces`, a worker keeps
  named project trees between tasks ([design 0039](design/0039-agent-workspaces.md)).
- **Files.** Inputs and outputs move as content-addressed blobs (BLAKE3). A blob that the other side
  already holds is not sent again ([design 0006](design/0006-content-addressed-data-plane.md)).
- **Clients.** `oxideswarm submit`, `status`, `workers`, `result`, `cancel`, `doctor` and the MCP
  server all speak the same protocol. Before they change anything, they check that the master runs
  a compatible version ([design 0040](design/0040-protocol-versioning.md)).
- **Network.** On a LAN everything uses TCP port `8088`. Across networks, `master --p2p` publishes
  an iroh ticket, and machines then connect directly through NAT or through a relay. That needs
  outbound Internet access to the public n0 relays, or to your own relay (`--relay-url`,
  [guide](guides/self-hosted-relay.md)).

**Also included:**
- **Map/reduce:** `oxideswarm mapreduce` has built-in kernels, or it ships your own scripts
  ([design 0016](design/0016-mapreduce-cli-script-shipping.md)).
- **Web dashboard:** live workers, tasks, links, and cluster **Members** administration (view
  enrolled members and active lanes, approve/reject pending enrollments, rename/revoke members,
  create/revoke invites under `Admin` scope) over plain HTTP. It listens on loopback by default,
  and needs a token once the master has a secret.
- **Observability:** Prometheus metrics at `GET /metrics` on the dashboard listener (`Observer`
  scope when authentication is active) and opt-in OTLP/HTTP JSON task lifecycle traces when built
  with `--features otel` (`OTEL_EXPORTER_OTLP_ENDPOINT` / `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`,
  `OTEL_SERVICE_NAME`; [design 0050](design/0050-scale-out-architecture.md)).
- **Discovery:** `--master auto` finds a master on the LAN through an authenticated UDP beacon,
  falls back to an HTTP `/api/discovery/probe` on `--web-ui-addr` / candidate hosts, and falls back
  across subnets to a standalone keyed HTTP rendezvous registry (`oxideswarm rendezvous` on `:8090`,
  [design 0066](design/0066-usable-rendezvous-discovery.md)) using deterministic Ed25519 lease
  keys, MAC-protected `p2p_ticket` P2P fallback, and upfront rejection of unsupported `https://`
  rendezvous URLs (terminate TLS in a local reverse proxy).
- **Host protection:** above 85 % host CPU, the master stops sending new tasks to that worker
  (`--max-host-cpu-pct`). When queued tasks skip with `ScheduleSkipReason::AllEligibleWorkersSaturated`,
  the master emits a warning containing `"saturated"` once per change of the connected busy-worker
  set (excluding `Disconnected` workers and capability/GPU mismatches such as `NoGpuWorkersAvailable`,
  [design 0099](design/0099-scheduler-backpressure-visibility.md)). Tasks run at below-normal priority.
  On Windows, task processes and host probes run without a console window (`CREATE_NO_WINDOW`, also
  under `--isolation off`), so Ctrl+C in the worker's console reaches only the worker, which then
  stops its tasks ([design 0108](design/0108-windows-tasks-without-console-windows.md)).
- **Output capture:** up to 10 MiB per stream, keeping both the head and the tail, so a long build
  log still ends with its summary ([design 0022](design/0022-head-and-tail-stream-capture.md)).
- **GPU:** a worker built with `--features gpu-wgpu` detects GPU compute hardware (`--gpu`,
  optional `--vram-mb <MB>`), verifies matrix multiplication on Metal, Vulkan or DirectX 12 against
  a CPU sample (`--type gpu`), and executes GPU command tasks (`submit --gpu --vram-mb <MB>`,
  [design 0068](design/0068-task-vram-accounting.md)). On macOS, a `--features gpu-wgpu` worker
  probes `MTLDevice.recommendedMaxWorkingSetSize` and `hasUnifiedMemory` at startup: if `--vram-mb`
  was not explicitly overridden, `vram_mb` defaults to the Metal working-set limit and the worker
  tags itself `opt:unified-vram` so the master bounds live usable GPU memory by `ram_available_mb`
  from heartbeats (`opt:usable-vram-mb=<MB>`, `workers --json` `usable_vram_mb`, no wire change;
  [design 0067](design/0067-multi-node-llm-serving-and-admission.md) D2). When live usable GPU
  memory drops below a task's `vram_mb` while staying within the static `vram_mb` ceiling, the task
  waits in the queue instead of failing. On Windows, a `--features gpu-wgpu` worker queries DXGI
  `IDXGIAdapter3::QueryVideoMemoryInfo` (`DXGI_MEMORY_SEGMENT_GROUP_LOCAL`, directly through the
  `wgpu` DX12 HAL adapter or via `CreateDXGIFactory1` when `wgpu` selects Vulkan) and defaults
  `vram_mb` to `Budget - CurrentUsage` when `--vram-mb` was not explicitly overridden (adding
  `opt:unified-vram` for integrated WDDM GPUs). On discrete NVIDIA GPUs without `--vram-mb`, the
  worker also polls `nvidia-smi` (via full system path, every `15 s`, off async threads) for
  whole-card free memory and advertises `min(budget, free + engine_held)` at startup and, while
  idle, re-registers cleanly whenever the figure changes by more than `1 GiB` for `30 s` (at most
  once a minute, no wire change). AMD GPUs, Linux NVML/sysfs, and heartbeat-level discrete VRAM
  delta updates remain follow-ups. Under `--isolation fs`, native Metal
  (macOS) and Vulkan/CUDA/OptiX (Windows) run directly, and `--isolation-read-dir <DIR>` grants
  read-only access to external Python, CUDA, or ML runtimes
  ([design 0074](design/0074-external-runtime-allowlist-and-gpu-workloads.md),
  [gpu-workloads.md](guides/gpu-workloads.md)). `--simulate-gpu` is a labelled CPU mode for
  tests, and the scheduler prefers real GPUs over it.
- **3D tasks:** procedural mesh generation and auto-rigging. They are available only in a worker
  built from source with the Cargo feature `3d`; the release archives do not include it
  ([details](#generative-3d-and-auto-rigging-3d-feature)).
- **Agent Mesh:** a separate WebSocket hub through which agents on several machines exchange
  messages and run each other's advertised commands, including `shell_exec`
  ([below](#agent-mesh-agent-mesh)).

| Port | Used for |
|---|---|
| `8088/tcp` | Cluster port: workers and clients connect here. It is the only valid `--master` target |
| `8080/tcp` | Dashboard, REST and WebSocket (loopback unless you ask). Also a worker's standby portal, which listens on all interfaces without authentication unless the worker runs with `--no-portal` |
| `8089/udp` | LAN discovery beacon (`--master auto`; move or turn off with `master --discovery-port`) |
| `8087/udp` | Short-code LAN pairing discovery (`oxideswarm invite --code` / `join --code`, plus an ephemeral TCP port while `invite --code` is waiting; [design 0052](design/0052-short-code-pairing.md)) |
| `8090/tcp` | Standalone HTTP rendezvous registry (`oxideswarm rendezvous`; `http://` only, use a reverse proxy for TLS) |

Details and the full table: [Network port topology](#network-port-topology) and
[docs/SECURITY.md](SECURITY.md#4-what-each-port-exposes).

## Set up a cluster

A macOS and Windows walk-through, checked end to end, is in
[docs/guides/two-machine-cluster.md](guides/two-machine-cluster.md); for adding a machine on the same LAN with a short spoken code, see [docs/guides/add-a-machine.md](guides/add-a-machine.md).

### Start the master and share the secret

```bash
# macOS / Linux: cluster port 8088 on every interface, dashboard on this machine only, plus a local worker
./switch_role.sh master
./switch_role.sh master --p2p              # also publish a P2P ticket for machines on other networks (see below)
./switch_role.sh master --dashboard-lan    # also open the dashboard (:8080) to phones / the LAN
./switch_role.sh master --no-worker        # master only

# the same by hand
./target/release/oxideswarm master --listen 0.0.0.0:8088
./target/release/oxideswarm master --listen 0.0.0.0:8088 --p2p --p2p-ticket-file ~/.oxideswarm/master_ticket.txt
```

Windows master: `windows\switch_role.cmd master [--p2p] [--lan-dashboard]`.

The first start of a master that other machines can reach creates **`~/.oxideswarm/cluster.secret`** and prints
where it is. **Copy that file to every machine that should join** (workers and anyone running `submit`), over a
channel you trust, for example:

```bash
scp user@master:~/.oxideswarm/cluster.secret ~/.oxideswarm/cluster.secret && chmod 600 ~/.oxideswarm/cluster.secret
```

(Windows: `%USERPROFILE%\.oxideswarm\cluster.secret`; a USB stick works too. Never chat, e-mail or cloud-synced folders.)
**Quick path: join with one token.** Instead of copying the file and typing the address, create a token on the
master and pipe it into `oxideswarm join` on the new machine (the token is as sensitive as the secret: send it over a
channel you trust, never through chat or e-mail, and never as a command line argument):

```bash
# on the master
./target/release/oxideswarm secret join-token --master 192.168.1.100:8088 > join.token
# on the new machine (token on standard input; saves the secret at mode 600 and the address, then runs the doctor checks)
./target/release/oxideswarm join < join.token && ./target/release/oxideswarm worker
```

A master bound to loopback only (plain `oxideswarm master`) needs no secret. The dashboard token is
`oxideswarm secret show --dashboard-token`. More: [docs/SECURITY.md](SECURITY.md).

### Connect workers

For a Mac and a Windows PC, follow [docs/guides/two-machine-cluster.md](guides/two-machine-cluster.md): it covers
the link (Wi-Fi, Ethernet, P2P), both roles and the check with `oxideswarm doctor`.

#### Windows: a background worker
Put the master's `cluster.secret` into `%USERPROFILE%\.oxideswarm\`, then in the `windows\` folder:
* Double-click [`windows/run_worker_silent.vbs`](../windows/run_worker_silent.vbs) (looks for the master with `auto`), or
* run `windows\switch_role.cmd worker <MASTER_IP>:8088`, or `windows\start_worker.cmd <MASTER_IP>:8088`
  (the worker uses the GPU only if `rusty-grid.exe` was built with `--features gpu-wgpu`, e.g.
  `./build_windows_worker.sh --gpu`; it then finds the card itself and prints the adapter at start-up, and
  without that feature it says so and advertises **no** GPU, also with `--gpu`), or
* install a service that starts at boot: `windows\install_service.cmd <MASTER_IP>:8088 C:\path\to\cluster.secret`
  (runs as the low-privilege virtual account `NT SERVICE\OxideSwarmWorker`, not SYSTEM; see
  [packaging/windows/README.md](../packaging/windows/README.md)).

#### Android phone
* **Termux worker (works with the secret today)**: [`packaging/android/termux`](../packaging/android/README.md): run
  `install_termux_daemon.sh`, put the master's cluster address (`<MASTER_IP>:8088`) and the copied secret in place,
  then `start_worker.sh --daemon`.
* **Android app (JNI)**: build `liboxideworker.so` first with `packaging/android/build_android_jni.sh --release --locked --target aarch64-linux-android`
  (and `--target x86_64-linux-android` for emulators) and then the APK ([guide](../packaging/android/README.md)). Supports native cluster secret configuration via
  `nativeSetClusterSecret`. The debug APK compiles, lints, and runs JVM unit tests in CI (`android app`, `AND-1`), while unified settings, live status, sleep evacuation, and emulator/phone tests remain open (`AND-2` to `AND-5` in [docs/BACKLOG.md](BACKLOG.md)).
* **Dashboard from the phone**: start the master with `--dashboard-lan`, open `http://<MASTER_IP>:8080` and log in with
  the token from `oxideswarm secret show --dashboard-token`. The page's **"Scan Master"** button probes the current
  host, hosts saved in the browser and hosts the master lists in `/api/status`; it does not scan your subnet.

#### Swap the master and worker roles
* On the Windows PC: `windows\switch_role.cmd master` (or menu option `1`).
* On the Mac: `./switch_role.sh worker <WINDOWS_IP>:8088` (or menu option `2`).
Both machines need the same `cluster.secret` first. Nothing else is killed: the launchers stop only the processes
they started (PID files in `~/.oxideswarm/run`).

#### Machines on other networks (P2P)

This needs both the ticket and the secret.
When two machines are on different networks (e.g., laptop on remote Wi-Fi, desktop compute node at home/office):
1. **On the Master coordinator**, enable P2P: `./switch_role.sh master --p2p` (or `oxideswarm master --listen 0.0.0.0:8088 --p2p --p2p-ticket-file ~/.oxideswarm/master_ticket.txt`). The master requires outbound Internet access to reach public Iroh (n0) DERP relays.
   - The connection ticket is written to `~/.oxideswarm/master_ticket.txt`, printed in console output, or copied via the **"📋 Copy P2P Ticket"** button in the Web Dashboard.
   - The ticket remains deterministic across restarts if `~/.oxideswarm/master_key.bin` is preserved and relays are reachable during startup.
2. **Copy the cluster secret** `~/.oxideswarm/cluster.secret` from the Master to the worker machine via `scp`, SSH, or physical USB drive. The P2P ticket provides address routing only and does not establish authorization; workers refuse pairing if the secret is missing (unless `--insecure` is explicitly passed).
3. **On the Worker machine**:
   - **macOS / Linux**: Run `./connect_remote.sh "<TICKET>" --secret-file /path/to/cluster.secret` (or execute without arguments to paste interactively). The ticket is persisted to `~/.oxideswarm/remote-worker.toml` (mode 0600) without modifying default configs. Pass `--service` to install a user-level LaunchDaemon on macOS.
   - **Windows**: Double-click [`connect_remote.cmd`](../connect_remote.cmd) and paste the ticket when prompted (avoid passing JSON via command-line arguments to prevent shell character stripping). The script requests elevation, installs the `OxideSwarmWorker` service under the virtual account `NT SERVICE\OxideSwarmWorker`, and awaits registration confirmation.
4. **Automated Path Routing**:
   - Nodes attempt UDP hole-punching for direct zero-broker connectivity (`🟢 Direct P2P | <RTT>ms`).
   - If UDP traffic is restricted by carrier CGNAT or firewalls, traffic automatically routes through encrypted HTTPS relays (`🟣 DERP Relay | <RTT>ms`).
   - Comparative performance benchmarks are documented in the [Interconnect Benchmark Report](../benchmarks/interconnect/COMPARATIVE_INTERCONNECT_BENCHMARK.md).
   - P2P communication is encrypted via TLS by Iroh, in addition to HMAC-SHA256 cluster secret verification.

#### Shared-folder reachability probe
A lightweight utility for two machines sharing a cloud-synchronized folder (e.g., Google Drive, OneDrive, or local NFS/SMB share) to verify peer visibility:
- **Role Assignment (SERVER / CLIENT)**: Mediated via ephemeral `claim_<platform>.json` tokens in the shared directory (claims older than 180 seconds are invalidated).
- **HTTP Ping on Port 8085**: Direct reachability check between hosts; writes `ping_success.txt` upon verification or generates detailed troubleshooting logs.
- **Process & Secret Isolation**: The probe does not interact with the Rust compute grid (ports 8088, 8080, 8089) and never exchanges tickets or secrets. Secrets must never be stored in cloud-synced storage.
- For complete details, see [scripts/sync_network/README.md](../scripts/sync_network/README.md).

### Troubleshooting

Start with `oxideswarm doctor --expect-workers <N>` on any machine that holds the secret: it names the check that fails.

| Symptom | Likely cause and fix |
| :--- | :--- |
| `submit` warns that no connected worker matches the placement constraints | `--os`, `--arch`, `--worker` or `--require-tag` names something no connected worker has. The task waits in the queue; start that worker or fix the constraint (`workers --json` lists the `os:`, `arch:`, `id:` and user tags). |
| `Authentication required: ...` / `refusing to connect ... without a cluster secret` (exit code 6) | This machine has no (matching) secret. Copy `~/.oxideswarm/cluster.secret` from the master, or pass `--secret-file PATH`. `--insecure` skips the check and is only for networks you fully control. |
| `Authentication failed` | The secrets differ, e.g. the master ran `secret generate --force`. Copy the master's file again and restart the worker. |
| Worker logs `Connection refused` or times out | Wrong port (use the **cluster** port 8088, not the dashboard's 8080); the master listens on loopback only (the default; start it with `--listen 0.0.0.0:8088`); a firewall blocks 8088. |
| A worker started without `--master` never registers and logs P2P or `Invalid P2P ticket` errors | A stale `p2p_ticket` sits in the config file the CLI auto-loads (`RUSTY_GRID_CONFIG` or `~/.oxideswarm/rusty-grid.toml`). Pass `--master HOST:8088` (which overrides `[worker].p2p_ticket`) or remove `p2p_ticket` from the config file. `connect_remote.sh` now writes `remote-worker.toml` instead and never touches `rusty-grid.toml`. |
| `submit` fails with `Task queue is full (<N> queued or running tasks; wait, or raise --max-queue-size)` (exit code 1) | The master has `<N>` active (queued, scheduled, running, or retrying) tasks and reached `--max-queue-size`. Wait for running tasks to finish, or restart the master with a higher `--max-queue-size`. |
| `--master auto` finds nothing | The UDP beacon (`:8089`) is not routed (Wi-Fi client isolation, another subnet, VPN) or the beacon's secret does not match. Use `HOST:8088`. |
| Dashboard answers `401` or shows a login prompt | Paste the token from `oxideswarm secret show --dashboard-token` (on the master). A phone can only reach the dashboard if the master was started with `--web-ui-addr 0.0.0.0:8080` / `--dashboard-lan`. |
| `Address already in use` on 8088 | Another master, or the agent-mesh hub (it also defaults to 8088). Stop it or choose another port (`OXIDESWARM_CLUSTER_PORT` for the launchers, `--listen` by hand). |
| P2P pairing hangs | The master needs `--p2p` and Internet access to the public relays; the pairing machine needs the ticket **and** the secret. |
| `GPU tasks never reach the GPU` / `worker starts with "no GPU is advertised"` | The binary was built without the wgpu engine. Rebuild with `cargo build --release --bin oxideswarm --features gpu-wgpu` (Windows cross-build: `./build_windows_worker.sh --gpu`); the worker prints `GPU compute enabled on <adapter>` at start-up when it works (see [Install](#install) and the `gpu-wgpu` archives). `--gpu` on a binary without the engine is ignored with a warning. |
| A GPU task fails with `GPU unavailable` / `GPU device error` | The worker advertised a GPU but the engine could not use it (no adapter, driver reset). The task failed instead of running on the CPU; the next task rebuilds the engine. Check the worker log. |

## Platform support

| Platform | Release archive | Checked by | Notes |
|---|---|---|---|
| macOS, Apple Silicon | `aarch64-apple-darwin` | CI on every pull request (clippy and the full test suite); live two-machine runs on 2026-11-09 | `--isolation fs` uses `sandbox-exec` |
| macOS, Intel | `x86_64-apple-darwin` | Release build only; not tested | |
| Windows 11, x86_64 | `x86_64-pc-windows-msvc` | CI on every pull request; live runs on Windows 11 on 2026-11-09 (worker, USB kit, released archive) | `--isolation fs` uses an AppContainer; `cargo` and `--workspaces` run inside it on a worker that is not elevated (FEAT-3d). The `.ps1`, `.cmd` and `.vbs` launchers are checked as text only |
| Linux, x86_64 | `x86_64-unknown-linux-gnu` (glibc 2.35 or newer) | CI on every pull request; benchmark in an arm64 VM | `--isolation fs` uses Landlock and seccomp. Under `fs+net` it adds a private network namespace where the host allows unprivileged user namespaces; seccomp blocks sockets either way |
| Android, ARM64 | none (cross-compile with the NDK; debug APK artifact in CI) | Host-side unit tests; Termux scripts tested with fake binaries; Android debug APK build, lint, and JVM unit tests in CI (`AND-1`) | Not run on an emulator or device yet (`AND-2` to `AND-5`) |

Each archive has a `-gpu` variant built with `--features gpu-wgpu`.

## Status and limits

OxideSwarm `0.5.1` covers the user story above. What it does not do yet:

| Limit | Effect | Planned work |
|---|---|---|
| Delivery is at least once | A task can run twice after a worker is lost, so tasks with side effects must be idempotent | None; session resume (FEAT-1) and crash containment (FEAT-2) shrink the window |
| One master, no automatic failover | The master is a single point of failure; `--state-dir` makes a restart lossless, but a person restarts it | SCALE-4 ([design 0050](design/0050-scale-out-architecture.md)) |
| Per-machine enrollment is not yet verified across two real networks | `oxideswarm invite`, `join` and `members` (`ENROLL-1a`, `ENROLL-1b`) enrol per-machine keys under `--auth members|both`. `members revoke` (`ENROLL-1c` steps 1–2, `#596` in `0.4.9`, `STORE_FORMAT_VERSION = 5`) and the dashboard **Members** tab (`ENROLL-1d`) block future handshakes, close every worker and client connection of the member across TCP and P2P lanes, cancel active tasks submitted by the revoked member, and requeue its worker tasks immediately. Only the live two-network `--p2p` run remains open | `ENROLL-1` ([design 0051](design/0051-machine-identity-and-invites.md)) |
| On Windows, `cargo` under isolation needs a worker that is not elevated | Since release `0.1.2` (FEAT-3d) a Windows workspace worker runs with `--isolation fs`; an elevated worker drops `tool:cargo` | Run the worker as an ordinary user ([design 0033](design/0033-os-level-task-isolation.md) D4) |
| Workspace trees skip symbolic links that leave the tree or traverse another link, and creating links on Windows needs Developer Mode | Out-of-tree or chained links are skipped with a notice; a Windows worker without Developer Mode skips symbolic links during sync and prints a warning to the task's `stderr` | By design ([design 0039](design/0039-agent-workspaces.md) W11) |
| Process task checkpoint resumption is cooperative | Process tasks that emit `OXCP1` in-band checkpoints or write to `$OXIDESWARM_CHECKPOINT_DIR` resume after worker loss (`FEAT-5`, [design 0102](design/0102-process-task-checkpoints.md)); tasks that do not emit checkpoints restart from the beginning | By design (transparent OS process snapshot/restore is out of scope) |
| User GPU workloads run on macOS and Windows under `--isolation fs` via `--isolation-read-dir`; Linux isolation omits GPU devices | The built-in GPU task is a verified matrix-multiply benchmark. Command tasks run native Metal (Apple Silicon) and Vulkan/CUDA/OptiX (Windows NVIDIA) under `--isolation fs`, `--isolation-read-dir` exposes external Python/ML runtimes read-only ([gpu-workloads.md](guides/gpu-workloads.md); cross-machine `--isolation off` baseline in [benchmarks/gpu-run](../benchmarks/gpu-run/README.md)), `--vram-mb` (FEAT-9a) reserves static VRAM on `master`, on macOS (`--features gpu-wgpu`) `vram_mb` defaults to Metal `recommendedMaxWorkingSetSize` with unified-memory live usable VRAM bounded by heartbeat `ram_available_mb` (`opt:unified-vram`, `opt:usable-vram-mb=<MB>`), and on Windows (`--features gpu-wgpu`) `vram_mb` defaults to DXGI `QueryVideoMemoryInfo` local `Budget - CurrentUsage`; Linux Landlock lacks `/dev/nvidia*` and `/dev/dri/*` rules, and Linux NVML/sysfs plus heartbeat-level discrete VRAM polling remain open | `R20` (Linux), `FEAT-9b` (Linux / heartbeat discrete VRAM polling, [design 0067](design/0067-multi-node-llm-serving-and-admission.md)), [design 0074](design/0074-external-runtime-allowlist-and-gpu-workloads.md) |
| The Android app is not verified on a device yet | Debug APK builds, lints, and runs JVM unit tests in CI (`AND-1`), while settings/status wiring, sleep evacuation, and emulator/phone verification remain open; phones join through Termux today | AND-2 to AND-5 |
| Compatibility spans one protocol version, newer master first | A `protocol 13` master serves `0.5.0`–`0.5.1` (`protocol 12`) workers and clients (preserving `cached` results and live output streaming) and refuses `0.4.9`–`0.4.11` (`protocol 11`) and older peers; an older master refuses newer peers, and a peer two versions behind is refused (upgrade `0.4.11` to `0.5.1` first, then upgrade the master) | PROTO-5 (`release-skew` runs in CI against `v0.5.1`) |

The plan and the order of the work are in [docs/ROADMAP.md](ROADMAP.md). Every item, with its
evidence and its "done when", is in [docs/BACKLOG.md](BACKLOG.md).

**Long-term goal.** Grow OxideSwarm from one owner's machines into an open compute network, where
anyone can offer idle compute and anyone can use it, safely and with results that can be checked.
It takes years and stages that are each useful alone: a WebAssembly task type, federation between
trusted clusters, then a public pool with verified results. The draft is
[design 0054](design/0054-open-compute-network.md) and Phase H of the roadmap.

## Security

- A master that other machines can reach (`--listen 0.0.0.0:8088` or `--p2p`) creates
  `~/.oxideswarm/cluster.secret` and refuses peers without it. Workers and clients refuse a remote
  master without a secret unless you pass `--insecure`.
- The handshake authenticates both sides, and every later frame is a ChaCha20-Poly1305 record.
- The dashboard listens on loopback by default. Once the master has a secret, it needs a token
  (`oxideswarm secret show --dashboard-token`).
- `--insecure` turns off the secret requirement; use it only on a network you fully control. The
  current handshake (OXS-AUTH v2) has no forward secrecy.
- A master accepts workers and clients that run the previous protocol version (one version back,
  [design 0083](design/0083-one-version-window.md)), and refuses anything older; a newer worker or
  client is refused by an older master. Upgrade and restart the master first, then the workers and
  clients one at a time ([CHANGELOG](../CHANGELOG.md), [DEPLOYMENT.md](../DEPLOYMENT.md) section 3.5).
- **Anyone who holds the secret can run commands on every worker.** Share it only with machines you
  trust. Run workers with `--isolation fs` where you can, and never run a worker as root or SYSTEM.

The threat model, what each port exposes and how to rotate the secret are in
[docs/SECURITY.md](SECURITY.md).

## Agent Mesh (`agent-mesh`)

OxideSwarm also contains an agent-to-agent communication layer (`crates/agent_mesh`) that lets coding agents on
**Windows, macOS, Ubuntu Linux and Android (Termux / ADB)** discover peers, transmit data payloads and route
structured commands. Nodes execute only 5 advertised commands (`echo`, `ping`, `system_info`, `sha256_verify`,
`shell_exec`); `shell_exec` can be disabled with `--no-shell`. Treat the hub token like a password.

```text
                      ┌─────────────────────────────────┐
                      │         OxideRelay Hub          │
                      │    (axum / tokio-tungstenite)   │
                      │      Active Node Catalog        │
                      └───────▲───────▲────────▲────────┘
                              │       │        │
                Persistent WS │       │ WS     │ Persistent WS
                    (outbound)│       │        │ (outbound)
                              ▼       ▼        ▼
            ┌─────────────────┐ ┌───────────┐ ┌───────────────────┐
            │ Node 1: Windows │ │Node 2: Mac│ │ Node 3: Android   │
            │ Coding Agent    │ │Coding Agt │ │ Coding Agent      │
            └─────────────────┘ └───────────┘ └───────────────────┘
```

### Key capabilities
- **Outbound-only nodes**: nodes connect out to the hub over WebSocket, so they need no inbound port (the hub host does).
- **Explicit point-to-point addressing** (`from: "node-1"`, `to: "node-3"`); the hub enforces that `from` is the registered node id and rejects duplicate ids.
- **Dual runtime**: Rust binary `agent-mesh`, and a dependency-light Python client `scripts/agent_node.py`.
- **Delivery tracking & integrity**: correlation ids, `DeliveryAck` / `DeliveryNack`, SHA-256 verification of data payloads.
- **Authentication**: the hub listens on `127.0.0.1:8088` by default; a non-loopback `--listen` needs `--token` (or `OXIDE_MESH_TOKEN`), or `--insecure`. `ws://` is not encrypted, so use `wss://` behind a TLS proxy or a VPN / SSH tunnel, and **never expose the hub to the Internet**.
- **Launchers**: every node launcher accepts `--no-shell` (PowerShell: `-NoShell`) or `OXIDE_MESH_NO_SHELL=1`. A node logs a warning, never the token, when it sends a token over `ws://` to a host that is not on loopback, and `run_agent_node_adb.sh` hands the token to the phone on standard input instead of the `adb shell` command line.

### Quickstart
```bash
# 1. Build the Agent Mesh CLI:
cargo build --release -p agent_mesh

# 2. Pick a hub token and start the hub. The hub also defaults to port 8088, which the grid master uses,
#    so give it another port when both run on one machine:
export OXIDE_MESH_TOKEN="$(openssl rand -hex 24)"
./target/release/agent-mesh hub --listen 127.0.0.1:8090          # loopback; use 0.0.0.0:8090 + token for a LAN

# 3. Connect an agent node (Windows / Mac / Linux / Android); every command below reads OXIDE_MESH_TOKEN:
./target/release/agent-mesh node --hub ws://127.0.0.1:8090/ws --id node-mac-1 --platform macos
python3 scripts/agent_node.py --hub ws://127.0.0.1:8090/ws --id node-android-3 --platform android
# To persist verified incoming data payloads atomically to disk, add --inbox-dir (quota: 1024 MiB and
# 10000 files unless --inbox-max-mb / --inbox-max-files say otherwise):
./target/release/agent-mesh node --hub ws://127.0.0.1:8090/ws --id node-mac-1 --platform macos --inbox-dir ./mesh-inbox
# To disable shell command execution on untrusted nodes, add --no-shell:
./target/release/agent-mesh node --hub ws://127.0.0.1:8090/ws --id node-mac-1 --platform macos --no-shell

# 4. Route a command or verified data payload from any node or terminal:
./target/release/agent-mesh send --hub ws://127.0.0.1:8090/ws --to node-android-3 --command shell_exec --args '{"cmd": "uname -m"}'
./target/release/agent-mesh data --hub ws://127.0.0.1:8090/ws --to node-mac-1 --payload "hello-mesh" --timeout-ms 10000
./target/release/agent-mesh data --hub ws://127.0.0.1:8090/ws --to node-mac-1 --payload-file ./artifact.bin --timeout-ms 10000   # use `-` for stdin

# 5. Query the online nodes catalog:
./target/release/agent-mesh list --hub ws://127.0.0.1:8090/ws
```

#### Master Grid Runtime Integration (`--grid-master` / `--grid-connect`)

- `--grid-master [ADDR]` (`OXIDE_GRID_MASTER`): makes `agent-mesh hub` start its own embedded Master Grid coordinator on `ADDR` (defaults to `127.0.0.1:0`). It does not connect to an already-running master, so give it a free port.
- `--grid-connect <HOST:PORT>` (`OXIDE_GRID_CONNECT`, conflicts with `--grid-master`): attaches `AgentGridBridge` as a **client** to an already-running Master (`HOST:PORT`, bare `HOST` defaulting to `:8088`, `auto` / `auto:<PORT>`, or an iroh P2P ticket; [design 0104](design/0104-mesh3-remote-master-bridge.md)). **Worker-join requirement:** `--grid-connect` connects only as a client, not a worker, so at least one `oxideswarm worker` must join the running Master for bridged tasks to schedule and run.

A non-loopback `--grid-master` or `--grid-connect` target (as well as `auto` or P2P targets) refuses to run unauthenticated without `--insecure` (CLI flag only; no environment variable): pass `--secret` (`OXIDESWARM_SECRET`), `--secret-file` (`OXIDESWARM_SECRET_FILE`, else `~/.oxideswarm/cluster.secret`), or `--master-key` (`RUSTY_GRID_MASTER_KEY`, OXS-AUTH v3 using `~/.oxideswarm/node.key`). Use `--relay-url` (`RUSTY_GRID_RELAY_URL`) for custom P2P relays, and `--max-active-mb <MB>` (`RUSTY_GRID_MAX_ACTIVE_MB`, default 256 MiB, minimum 1 MiB) for embedded `--grid-master` queue budgets. On `--grid-connect`, auth/version/config errors fail fast on startup, whereas a transiently unreachable Master attaches the bridge with a warning and `/api/nodes` reports `"grid"` `"status": "offline"` until the Master responds (`"online"`).

```bash
# Option A: start the hub with an embedded master on 127.0.0.1:9088 (loopback):
./target/release/agent-mesh hub --listen 127.0.0.1:8090 --grid-master 127.0.0.1:9088 --max-active-mb 512

# Option B: attach the hub to an already-running Master (with joined oxideswarm worker nodes):
./target/release/agent-mesh hub --listen 127.0.0.1:8090 --grid-connect 127.0.0.1:8088

# When either --grid-master or --grid-connect is configured, agent mesh nodes can dispatch:
# grid_compute/compute, grid_compile/grid_compilation/compile, grid_submit/submit,
# grid_status/status, grid_result/result, grid_cancel/cancel,
# grid_3d_generate/3d_generate/generate_3d, and grid_auto_rig/auto_rig.
# An argument of the wrong JSON type is refused with an error that names it.
# Caller `tags` are preserved and `placement` (`os`, `arch`, `worker`, `isolation`,
# `require_tags`, `require_tools`/`tools`), inline `files`/`staged_files` (never hub-local
# disk paths), `outputs`/`expected_outputs` -> `payload["artifacts"]` (with SHA-256),
# and `wait: false|true` are supported (non-null `workspace` is refused upfront).
# When neither --grid-master nor --grid-connect is set, grid envelopes return ERR_BRIDGE_NOT_CONFIGURED.
```

*Platform guides: [DEPLOYMENT.md](../DEPLOYMENT.md).*

## Command line reference

### Common commands

`oxideswarm` and `rusty-grid` are the same program (`rusty-grid` is the older name; use either). Every command
accepts `--help`. Clients and workers read the cluster secret from `--secret-file`, `OXIDESWARM_SECRET_FILE`,
or `~/.oxideswarm/cluster.secret`.

```bash
# Master. Default listen is 127.0.0.1:8088 (this machine only); other machines need 0.0.0.0:8088.
./target/release/oxideswarm master --listen 0.0.0.0:8088
# Persist the task queue across master restarts (snapshot.bin + journal.bin; defaults --blob-dir to <DIR>/blobs):
./target/release/oxideswarm master --listen 0.0.0.0:8088 --state-dir ~/.oxideswarm/state
# Raise active and finished-task memory budgets (each defaults to 256 MiB):
./target/release/oxideswarm master --listen 0.0.0.0:8088 --max-active-mb 512 --max-retained-mb 512
# Dashboard on the LAN as well (explicit; default is loopback):
./target/release/oxideswarm master --listen 0.0.0.0:8088 --web-ui-addr 0.0.0.0:8080
# Start a standalone Tier 3 HTTP rendezvous registry (multi-cluster via Ed25519 keyed leases; put behind a TLS reverse proxy if exposed publicly):
./target/release/oxideswarm rendezvous --listen 0.0.0.0:8090
# Register a master with a Tier 3 HTTP rendezvous registry (`https://` URLs are rejected; use `http://`):
./target/release/oxideswarm master --listen 0.0.0.0:8088 --rendezvous http://rendezvous.example.com:8090

# Invite and enrol a machine with its own key (design 0051): create an invite on the master, redeem on the new machine, approve on the master
./target/release/oxideswarm invite --master 192.168.1.100:8088 [--roles worker,client] [--uses 1] [--expires 24h] [--p2p-ticket-file ~/.oxideswarm/master_ticket.txt]
./target/release/oxideswarm join [--replace-master] [--expect-workers N] [--no-doctor] < invite.token
# Or pair on the same LAN with a short one-time code (design 0052, no copy-and-paste):
./target/release/oxideswarm invite --code [--master 192.168.1.100:8088] [--roles worker,client] [--expires 10m]
./target/release/oxideswarm join --code <N>-<word>-<word> [--pair-host <HOST:PORT>]
# Or build and use an encrypted USB setup kit (design 0053):
./target/release/oxideswarm usb create <DIR> --machines <N> [--expires 7d] [--roles worker] [--archives <DIR>|--download]
./target/release/oxideswarm join --invite-file <INVITE_OXS>
./target/release/oxideswarm invite --revoke <INVITE_ID>
./target/release/oxideswarm members pending
./target/release/oxideswarm members approve <PENDING_ID> --code <NNNNNN> [--fingerprint <XXXX-XXXX-XXXX-XXXX>]
./target/release/oxideswarm members list
# When migrating a stopped named worker (--name <NAME>) from v2 shared-secret to v3 under --auth both, release its prior v2 worker_id claim:
./target/release/oxideswarm members release-worker <WORKER_ID>

# Join a machine with one shared-secret token (design 0048): print on the master, read from standard input on the new machine
./target/release/oxideswarm secret join-token --master 192.168.1.100:8088 [--p2p-ticket-file ~/.oxideswarm/master_ticket.txt]
./target/release/oxideswarm join [--replace-secret] [--expect-workers N] [--no-doctor] < join.token

# Worker: --master takes the CLUSTER port (default 127.0.0.1:8088; a bare host gets :8088; 'auto' = LAN discovery)
./target/release/oxideswarm worker --master 192.168.1.100:8088
./target/release/oxideswarm worker --master 192.168.1.100:8088                  # a --features gpu-wgpu build finds and uses the GPU itself
./target/release/oxideswarm worker --master 192.168.1.100:8088 --gpu            # insist: warns and advertises no GPU if there is none / no wgpu
./target/release/oxideswarm worker --master 192.168.1.100:8088 --no-gpu         # keep this machine's GPU out of the grid
./target/release/oxideswarm worker --master auto --rendezvous http://rendezvous.example.com:8090  # discover via Tier 3 fallback

# Submit work (--command is the executable, arguments follow after --; the file must exist on the worker)
./target/release/oxideswarm submit --master 127.0.0.1:8088 --command echo --wait -- hello
./target/release/oxideswarm submit --master 127.0.0.1:8088 --command sha256sum --wait -- /path/present/on/the/worker
./target/release/oxideswarm submit --master 127.0.0.1:8088 --type gpu --gpu --wait   # routed to a worker that advertises a GPU

# Input and output files: send a file or a directory, bring back what the patterns select
# (files the master already holds are not sent again; outputs land in --output-dir at their sandbox paths; --output-dir requires --output)
./target/release/oxideswarm submit --input input.dat --output results.csv --output-dir out/ --command process_data -- input.dat results.csv
./target/release/oxideswarm submit --input ./my-crate:. --output 'target/release/my-crate' --output-dir out/ --timeout-secs 600 --command cargo -- build --release
./target/release/oxideswarm submit --input data/ --output 'reports/**/*.json' --type shell --script-file analyse.sh

# Worker with user tags (matched by `submit --require-tag`); os:/arch: tags are added automatically
./target/release/oxideswarm worker --master <MASTER_IP>:8088 --tag laptop --tag office
# A second worker on the same machine: give it its own name and no standby portal on :8080
./target/release/oxideswarm worker --master <MASTER_IP>:8088 --name <NAME>-2 --no-portal

# Pin a task to an OS, an architecture, a tag or one worker (a name, or an id from `workers --json`)
./target/release/oxideswarm submit --os windows --wait --command cmd -- /C ver
./target/release/oxideswarm submit --worker <WORKER_NAME> --wait -- uname -a
./target/release/oxideswarm submit --require-tag laptop --arch x86_64 --wait -- hostname

# Fan out across matching workers and print per-cell JSON records
./target/release/oxideswarm submit --matrix os=macos,windows,linux --json -- hostname
./target/release/oxideswarm submit --matrix tag=row-1,row-2 --matrix env:MODE=fast,slow --json -- sh -c 'echo "$MODE"'

# Fan out N parallel shards (1-based OX_SHARD_INDEX / OX_SHARD_TOTAL) or build a Rust workspace once per (os, arch)
./target/release/oxideswarm shard --count 4 --junit-out target/shard-junit.xml --shell -- 'pytest --splits "$OX_SHARD_TOTAL" --group "$OX_SHARD_INDEX" --junitxml=junit.xml'
./target/release/oxideswarm shard --count 4 --build-once --junit-out target/shard-junit.xml
./target/release/oxideswarm shard --count 4 --build-once --build-once-mode cargo --junit-out target/shard-junit.xml -- --workspace

# Send input with the task (each file at most 32 MiB): a script, standard input, environment variables
./target/release/oxideswarm submit --type shell --interpreter python3 --script-file job.py --wait
./target/release/oxideswarm submit --stdin-file data.txt --env MODE=fast --wait --command wc -- -l

# GPU task of a chosen size (default 64; up to 8192 on a real GPU, 2048 on the simulated one)
./target/release/oxideswarm submit --type gpu --matrix-dim 2048 --wait

# 3D mesh generation: default runs on CPU via procedural SDF and writes a glTF 2.0 binary asset
./target/release/oxideswarm submit --prompt "a solid cube" -o cube.glb --wait
./target/release/oxideswarm submit --prompt "robot" --engine sdf -o robot.glb --wait

# Inspect the grid, fetch task results, or cancel a task
./target/release/oxideswarm workers --master 127.0.0.1:8088
./target/release/oxideswarm workspaces --master 127.0.0.1:8088
./target/release/oxideswarm status --master 127.0.0.1:8088 --json
./target/release/oxideswarm result <TASK_ID> --wait --output-dir out/
./target/release/oxideswarm cancel <TASK_ID>

# Persistent agent workspaces: sync a project tree once and reuse its build directory across runs
./target/release/oxideswarm submit --workspace oxideswarm --wait --command cargo -- test -p rusty_grid_core --lib
./target/release/oxideswarm submit --workspace oxideswarm --no-sync --cwd crates/core --wait --command cargo -- test --lib
./target/release/oxideswarm mapreduce --master 127.0.0.1:8088 --input data.txt --mapper word_count --reducer sum
# `--mapper` / `--reducer` ship local .sh scripts to workers; `--map-cmd` / `--reduce-cmd` run scripts/binaries that are already on every worker
./target/release/oxideswarm mapreduce --master 127.0.0.1:8088 --input data.txt --mapper ./map.sh --reducer ./reduce.sh
./target/release/oxideswarm mapreduce --master 127.0.0.1:8088 --input data.txt --map-cmd "python3 /tmp/map.py" --reduce-cmd "python3 /tmp/reduce.py"

# Model Context Protocol (MCP) stdio server for AI coding assistants
./target/release/oxideswarm mcp --master 127.0.0.1:8088

# Check the whole cluster: every worker, process start-up, every GPU, spreading
# (exit code 0 = all checks passed, 1 = a check failed, 6 = authentication failed)
./target/release/oxideswarm doctor --expect-workers 2
./target/release/oxideswarm doctor --json --skip-gpu

# Secret management
./target/release/oxideswarm secret generate
./target/release/oxideswarm secret show --dashboard-token
```

Exit code `6` means authentication failed. Remote or auto-discovered masters are refused without a secret unless
you pass `--insecure` (`RUSTY_GRID_INSECURE=1`, or `insecure = true` under `[master]`, `[worker]`, `[submit]`, or `[status]` in `rusty-grid.toml`).

### Complete flag reference

Every subcommand inherits the global flags below and responds to `--help` (`-h`) and `--version` (`-V`).

#### Global Flags (`oxideswarm [GLOBAL_FLAGS] <SUBCOMMAND>`)
| Flag / Alias | Default / Env / Config | Description |
| :--- | :--- | :--- |
| `-c`, `--config <PATH>` | `RUSTY_GRID_CONFIG`, `~/.oxideswarm/rusty-grid.toml` | Path to configuration file (`./rusty-grid.toml` and `./rusty-grid.json` in the working directory are skipped with a `stderr` notice unless `--config <PATH>` or `RUSTY_GRID_CONFIG` is set) |
| `-v`, `--verbose` | `RUST_LOG=debug` | Enable verbose debug logging |
| `-q`, `--quiet` | `RUST_LOG=error` | Suppress informational output (errors only) |
| `--secret-file <PATH>` | `OXIDESWARM_SECRET_FILE`, `secret_file`, `~/.oxideswarm/cluster.secret` | File containing the 64-hex-character cluster secret (mode `0600`) |
| `--secret <HEX>` | `OXIDESWARM_SECRET`, `secret` | Cluster secret as 64 hex characters (hidden from `--help` because command-line arguments are visible in `ps`; prefer `--secret-file` or `OXIDESWARM_SECRET_FILE`) |
| `--master-key <HEX>` | `RUSTY_GRID_MASTER_KEY`, `master_key`, `[worker].master_key`, `[client].master_key`, `[submit].master_key`, `[status].master_key` | Pinned master static X25519 public key (64 hex characters) for OXS-AUTH v3 (`Noise_IK_25519_ChaChaPoly_BLAKE2s`) authentication using `~/.oxideswarm/node.key` ([design 0051](design/0051-machine-identity-and-invites.md)) |
| `-h`, `--help` | — | Print help information |
| `-V`, `--version` | — | Print version information |

#### `oxideswarm master` Flags
| Flag / Alias | Default / Env / Config | Description |
| :--- | :--- | :--- |
| `--listen <ADDR>` | `127.0.0.1:8088` (`RUSTY_GRID_MASTER_LISTEN`, `RUSTY_GRID_LISTEN`, `[master].listen`) | Grid TCP listen address (`0.0.0.0:8088` to accept workers on other machines) |
| `--port-file <PATH>` (alias `--portfile`) | `RUSTY_GRID_PORT_FILE`, `[master].port_file` | File path where the bound TCP grid port number is written |
| `--heartbeat-interval-secs <SECS>` (alias `--heartbeat-interval`) | `3` (`RUSTY_GRID_HEARTBEAT_INTERVAL_SECS`, `[master].heartbeat_interval_secs`) | Expected worker heartbeat interval in seconds |
| `--heartbeat-timeout-secs <SECS>` (alias `--heartbeat-timeout`) | `10` (`RUSTY_GRID_HEARTBEAT_TIMEOUT_SECS`, `[master].heartbeat_timeout_secs`) | Seconds without a heartbeat before a worker is marked dead |
| `--reaper-interval-secs <SECS>` (alias `--reaper-interval`) | `1` (`RUSTY_GRID_REAPER_INTERVAL_SECS`, `[master].reaper_interval_secs`) | Interval in seconds between dead-worker reaper sweeps |
| `--max-queue-size <N>` | Unbounded by count (`RUSTY_GRID_MAX_QUEUE_SIZE`, `[master].max_queue_size`) | Maximum queued or running (non-terminal) tasks allowed in the queue at once (minimum `1`; when full, `oxideswarm submit` exits `1` and advises waiting or raising `--max-queue-size`; `--max-active-mb` also bounds active queue memory) |
| `--max-batch-size <N>` | `1024` (`RUSTY_GRID_MAX_BATCH_SIZE`, `[master].max_batch_size`) | Maximum tasks placed in a single scheduling batch (minimum `1`; up to `16` consecutive batches drain per scheduler wake, [design 0050](design/0050-scale-out-architecture.md)) |
| `--scheduler-policy <POLICY>` | `weighted` (`RUSTY_GRID_SCHEDULER_POLICY`, `[master].scheduler_policy`) | Load-balancing policy across eligible workers: `weighted` (`weighted-least-loaded`), `least-loaded`, or `round-robin` |
| `--speed-hold-factor <FACTOR>` | `1.5` (`RUSTY_GRID_SPEED_HOLD_FACTOR`, `[master].speed_hold_factor`) | Hold-back factor for speed-aware placement (`0` turns D2 off; otherwise finite `> 1.0`; holds a repeated task or excludes clearly slower candidates when their expected run time is at least `factor` times the fastest worker's, [design 0060](design/0060-speed-aware-placement.md)) |
| `--default-retry-max <N>` | `3` (`RUSTY_GRID_DEFAULT_RETRY_MAX`, `RUSTY_GRID_MAX_RETRIES`, `[master].default_retry_max`) | Default maximum execution retries per task |
| `--max-host-cpu-pct <PCT>` | `85.0` (`RUSTY_GRID_MAX_HOST_CPU_PCT`, `[master].max_host_cpu_pct`) | Host CPU percentage ceiling before anti-stuttering backpressure throttles dispatch; when queued tasks skip with `ScheduleSkipReason::AllEligibleWorkersSaturated`, the master logs a warning once per change of the connected busy-worker set ([design 0099](design/0099-scheduler-backpressure-visibility.md)) |
| `--preserve-gpu <BOOL>` | `true` (`RUSTY_GRID_PRESERVE_GPU`, `[master].preserve_gpu`) | Reserve GPU workers for GPU-requiring tasks when CPU-only workers are available |
| `--fail-unfulfillable-tasks [BOOL]` | `false` (`RUSTY_GRID_FAIL_UNFULFILLABLE_TASKS`, `[master].fail_unfulfillable_tasks`) | When at least one connected (`Connected` or `Busy`) worker is schedulable, immediately fail tasks whose required capabilities or placement constraints no registered worker can satisfy (`--fail-unfulfillable-tasks` with no value sets `true`). This includes tasks requesting more `--vram-mb` than any connected discrete NVIDIA worker's currently advertised free GPU memory (without this flag, such tasks wait until the worker's GPU memory frees up and it re-registers). A task whose only matching worker is `Disconnected` stays queued until that worker reconnects or is pruned `1 hour` after its last heartbeat (`ReaperConfig::stale_worker_timeout` in `crates/master/src/reaper.rs`, no CLI flag), so a `--wait` caller blocks until then (or `--timeout-secs`). |
| `--p2p` | `false` (`RUSTY_GRID_P2P`, `[master].p2p`) | Enable Iroh QUIC/DERP P2P endpoint for NAT traversal |
| `--relay-url <URL>` | n0 public relays (`RUSTY_GRID_RELAY_URL`, `[master].relay_url`) | Custom `https://` iroh relay URL (`RelayMode::Custom` on `presets::Minimal`; refused without `https://`, with `user:password` credentials, or when `RUSTY_GRID_P2P_MINIMAL` is enabled, [design 0049](design/0049-custom-relay.md)) |
| `--p2p-ticket-file <PATH>` | `RUSTY_GRID_P2P_TICKET_FILE`, `[master].p2p_ticket_file` | File path where the generated P2P connection ticket is written |
| `--p2p-key-file <PATH>` (alias `--key-file`) | `~/.oxideswarm/master_key.bin` (`RUSTY_GRID_P2P_KEY_FILE`, `[master].p2p_key_file`) | Persistent P2P secret key file for stable NodeId and ticket across restarts |
| `--ephemeral-key` | `false` (`RUSTY_GRID_EPHEMERAL_KEY`) | Force a random ephemeral P2P key instead of persisting `master_key.bin` |
| `--wire-codec <CODEC>` | `bincode` (`RUSTY_GRID_WIRE_CODEC`, `[master].wire_codec`) | Wire format codec: `bincode` or `json` |
| `--web-ui-addr <ADDR>` | `127.0.0.1:8080` | Bind address for the embedded HTTP web dashboard (`0.0.0.0:8080` exposes it on the LAN) |
| `--dashboard-port <PORT>` | `8080` (`RUSTY_GRID_DASHBOARD_PORT`, `OXIDE_SWARM_DASHBOARD_PORT`, `[master].dashboard_port`) | HTTP port for the embedded web dashboard (ignored if `--web-ui-addr` is given) |
| `--dashboard-port-file <PATH>` | `RUSTY_GRID_DASHBOARD_PORT_FILE`, `OXIDE_SWARM_DASHBOARD_PORT_FILE`, `[master].dashboard_port_file` | File path where the bound dashboard HTTP port number is written |
| `--discovery-port <PORT>` | `8089` (`RUSTY_GRID_DISCOVERY_PORT`, `[master].discovery_port`) | UDP port of the discovery beacon; `0` turns the beacon off. A worker or client finds a moved beacon only with `--master auto:<PORT>`; plain `auto` probes `8089` |
| `--dev` | `false` (`OXIDE_DEV_MODE`) | Enable local development mode (bypasses dashboard token auth on loopback interfaces only) |
| `--auth-token <TOKEN:NAME:SCOPES>` | Repeatable | Register an explicit dashboard API bearer token with comma-separated scopes (`admin`, `submit`, `observer`) |
| `--auth <MODE>` | `both` (`RUSTY_GRID_AUTH`, `[master].auth`) | Peer admission mode ([design 0051](design/0051-machine-identity-and-invites.md)): `both` (admits v2 cluster-secret peers and v3 `members.json` peers), `secret` (admits v2 cluster-secret peers only), or `members` (admits v3 `members.json` peers only and refuses v2 peers with `"this master admits enrolled machines only; join with an invite"`) |
| `--insecure` | `false` (`RUSTY_GRID_INSECURE`, `[master].insecure`) | Allow a non-loopback or `--p2p` master to run without a cluster secret |
| `--max-retained-tasks <N>` | `10000` (`RUSTY_GRID_MAX_RETAINED_TASKS`, `[master].max_retained_tasks`) | Finished tasks retained in memory before evicting the oldest |
| `--max-retained-mb <MB>` | `256` (`RUSTY_GRID_MAX_RETAINED_MB`, `[master].max_retained_mb`) | Megabytes of finished-task payload and output retained in memory |
| `--max-active-mb <MB>` | `256` (`RUSTY_GRID_MAX_ACTIVE_MB`, `[master].max_active_mb`) | Megabytes of active (queued, scheduled, running, retrying) task payloads held at once (minimum `1`) |
| `--max-live-output-mb <MB>` | `32` (`OXIDESWARM_MAX_LIVE_OUTPUT_MB`, `RUSTY_GRID_MAX_LIVE_OUTPUT_MB`, `[master].max_live_output_mb`) | Megabytes of in-memory live task output buffered globally across running and recently finished tasks (`0` disables live buffering; additive on top of `--max-active-mb` and `--max-retained-mb`; per-task ring cap `256 KiB`, `16` subscribers per task / `256` globally, `30 s` post-terminal grace coupled to `TaskQueue` eviction, design 0109) |
| `--state-dir <DIR>` | In-memory only (`RUSTY_GRID_STATE_DIR`, `[master].state_dir`) | Directory of the durable task queue store (`store.lock`, `snapshot.bin`, `journal.bin`, and `action_cache.json`, mode `0700`/`0600` on Unix; persists task specs, `env`, `stdin`, and results in plaintext and defaults `--blob-dir` to `<DIR>/blobs` when `--blob-dir` is not set) |
| `--session-resume-hold-secs <SECS>` | `30` (`RUSTY_GRID_SESSION_RESUME_HOLD_SECS`, `[master].session_resume_hold_secs`) | Seconds a disconnected worker's running tasks are held for session resumption on every CLI master, even without `--state-dir` (`0` disables the hold for immediate failover; library `ServerConfig` defaults to `0` without `with_state_dir`; maximum `3600`, [design 0046](design/0046-master-durability.md)). When a TCP worker connection ends with an explicit peer close or reset (`EOF`, `ConnectionReset`, `ConnectionAborted`, `BrokenPipe`, `UnexpectedEof`) and the task still has retries left, the hold is capped at `12 s` (`min(session_resume_hold, 12 s)`) while a worker with an active resume window caps its reconnect dial pause at `1 s` (plus jitter); silent/reaper disconnects, QUIC lanes, and `max_retries = 0` tasks keep the full hold ([design 0126](design/0126-shorter-hold-after-a-closed-connection.md)). If a proxy or NAT repeatedly resets a live worker's TCP connection and the worker takes longer than `12 s` to reconnect, each missed hold charges one failover and consumes `max_failovers` sooner than a `30 s` hold |
| `--blob-dir <DIR>` | `<state_dir>/blobs` when `--state-dir` is set, else `~/.oxideswarm/blobs` (`RUSTY_GRID_BLOB_DIR`, `[master].blob_dir`) | Directory of the content-addressed blob store for task input and output files |
| `--blob-store-mb <MB>` | `4096` (`RUSTY_GRID_BLOB_STORE_MB`, `[master].blob_store_mb`) | Megabytes the master blob store holds before LRU eviction of unreferenced blobs; terminal task output pins hold at most half of this bound (releasing oldest pins early to ordinary LRU, never the newest task's), and the action cache (`--action-cache-mb`) is clamped at startup to at most a quarter of this bound so newly uploaded inputs and outputs keep headroom ([design 0006](design/0006-content-addressed-data-plane.md)) |
| `--action-cache-mb <MB>` | `512` (`RUSTY_GRID_ACTION_CACHE_MB`, `[master].action_cache_mb`) | Megabytes of pinned cached output blobs retained by the opt-in content-addressed action cache before LRU eviction (`0` disables caching; clamped at startup to at most a quarter of `--blob-store-mb` with one warning line naming both flags — default `512` against `4096` is unchanged; persists `<state_dir>/action_cache.json` when `--state-dir` is set, [design 0100](design/0100-action-cache.md)) |
| `--mapreduce-parallelism <N>` | `256` (`RUSTY_GRID_MAPREDUCE_PARALLELISM`, `[master].mapreduce_parallelism`) | Maximum map or reduce chunk tasks of one `mapreduce` job in flight at once |
| `--max-connections <N>` | `1024` (`RUSTY_GRID_MAX_CONNECTIONS`, `[master].max_connections`) | Maximum concurrent connections kept open on the grid port |
| `--max-pending-handshakes <N>` | `64` (`RUSTY_GRID_MAX_PENDING_HANDSHAKES`, `[master].max_pending_handshakes`) | Maximum connections allowed in the pre-authentication handshake state at once |
| `--rendezvous <URL>` | `OXIDESWARM_RENDEZVOUS`, `RUSTY_GRID_RENDEZVOUS` | `http://HOST[:PORT][/PATH]` URL of Tier 3 HTTP rendezvous registry for cross-subnet discovery (`https://` is refused upfront; use a reverse proxy for TLS) |

#### `oxideswarm worker` Flags
| Flag / Alias | Default / Env / Config | Description |
| :--- | :--- | :--- |
| `--master <ADDR\|auto>` | `127.0.0.1:8088` when no P2P ticket is set (`RUSTY_GRID_MASTER_ADDR`, `RUSTY_GRID_MASTER`, `[worker].master`) | Master grid port address (`HOST:8088`, bare `HOST`, or `auto` for LAN discovery; passing a P2P ticket here fails upfront with a hint to use `--p2p-ticket`; when set alongside `--p2p-ticket`, acts as TCP fallback if P2P dial fails) |
| `--p2p-ticket <TICKET>` | `RUSTY_GRID_P2P_TICKET`, `[worker].p2p_ticket` | Iroh P2P connection ticket for joining a remote master across NAT/WAN (dials P2P only with no TCP fallback to `127.0.0.1:8088` unless an explicit `--master` / env / `[worker].master` address is also configured) |
| `--relay-url <URL>` | n0 public relays (`RUSTY_GRID_RELAY_URL`, `[worker].relay_url`) | Custom `https://` iroh relay URL (`RelayMode::Custom` on `presets::Minimal`; refused without `https://`, with `user:password` credentials, or when `RUSTY_GRID_P2P_MINIMAL` is enabled, [design 0049](design/0049-custom-relay.md)) |
| `--name <NAME>` | Hostname (`RUSTY_GRID_WORKER_NAME`, `RUSTY_GRID_NAME`, `[worker].name`) | Worker node name override; persists worker UUID in `~/.oxideswarm/worker_id.<NAME>` |
| `--tag <TAG>` | Repeatable (`RUSTY_GRID_WORKER_TAGS`, `[worker].tags`) | User tag advertised to the master and matched by `submit --require-tag` (`os:`, `arch:`, `slots:`, `link:`, `id:`, `state:`, `iso:`, `tool:`, `feat:`, `ext:`, `proto:`, `opt:`, and `speed:` are reserved) |
| `--cores <N>` (alias `--cpu-cores`) | Auto-detected (`RUSTY_GRID_CORES`, `RUSTY_GRID_CPU_CORES`, `[worker].cores`) | Override advertised CPU core count |
| `--ram-mb <MB>` (aliases `--override-ram-mb`, `--ram`) | Auto-detected (`RUSTY_GRID_RAM_MB`, `RUSTY_GRID_OVERRIDE_RAM_MB`, `[worker].ram_mb`) | Override advertised RAM in megabytes |
| `--gpu` | `false` (`RUSTY_GRID_GPU`, `RUSTY_GRID_ENABLE_GPU`, `[worker].gpu`) | Insist on a real hardware wgpu adapter (warns if unavailable or built without `gpu-wgpu`) |
| `--no-gpu` | `false` (`RUSTY_GRID_NO_GPU`, `[worker].no_gpu`) | Never probe or advertise a GPU |
| `--simulate-gpu` | `false` (`RUSTY_GRID_SIMULATE_GPU`, `[worker].simulate_gpu`) | Test mode: advertise a simulated GPU backed by CPU execution (`is_simulated_gpu = true`) |
| `--gpu-name <NAME>` | Auto-detected (`RUSTY_GRID_GPU_NAME`, `[worker].gpu_name`) | Override advertised GPU model name |
| `--vram-mb <MB>` | Auto-detected (`RUSTY_GRID_VRAM_MB`, `RUSTY_GRID_GPU_VRAM_MB`, `OXIDE_SWARM_VRAM_MB`, `[worker].vram_mb`) | Override advertised GPU VRAM in megabytes (disables live free-VRAM polling; when unset with `--features gpu-wgpu`, defaults to `MTLDevice.recommendedMaxWorkingSetSize` on macOS and DXGI `QueryVideoMemoryInfo` local `Budget - CurrentUsage` on Windows, adding `opt:unified-vram` when unified, and on discrete NVIDIA GPUs tracks whole-card free memory via `nvidia-smi` every `15 s` while idle, re-registering when the figure changes by more than `1 GiB` for `30 s`, at most once a minute) |
| `--cuda` | Auto-detected (`RUSTY_GRID_CUDA`, `RUSTY_GRID_ENABLE_CUDA`, `OXIDE_SWARM_CUDA`, `[worker].cuda`) | Explicitly advertise CUDA support |
| `--no-cuda` | `false` (`RUSTY_GRID_NO_CUDA`, `RUSTY_GRID_DISABLE_CUDA`, `OXIDE_SWARM_NO_CUDA`, `[worker].no_cuda`) | Explicitly disable CUDA support |
| `--blender` | Auto-detected (`RUSTY_GRID_BLENDER`, `RUSTY_GRID_ENABLE_BLENDER`, `[worker].blender`) | Explicitly advertise headless Blender capability |
| `--no-blender` | `false` (`RUSTY_GRID_NO_BLENDER`, `RUSTY_GRID_DISABLE_BLENDER`, `OXIDE_SWARM_NO_BLENDER`, `[worker].no_blender`) | Explicitly disable headless Blender capability |
| `--blender-path <PATH>` | Auto-detected (`RUSTY_GRID_BLENDER_PATH`, `OXIDE_SWARM_BLENDER_PATH`, `BLENDER_PATH`, `[worker].blender_path`) | Path to Blender executable |
| `--blender-version <VER>` | Auto-detected (`RUSTY_GRID_BLENDER_VERSION`, `[worker].blender_version`) | Override advertised Blender version string |
| `--max-concurrency <N>` (alias `--max-concurrent-tasks`) | `max(1, cores - 1)` (`cores` when `--cores <N>` is given; `RUSTY_GRID_MAX_CONCURRENCY`, `RUSTY_GRID_MAX_CONCURRENT_TASKS`, `[worker].max_concurrency`) | Maximum concurrent tasks executed simultaneously on this worker |
| `--heartbeat-interval-secs <SECS>` (alias `--heartbeat-interval`) | `3` (`RUSTY_GRID_HEARTBEAT_INTERVAL_SECS`, `[worker].heartbeat_interval_secs`) | Fallback heartbeat interval in seconds |
| `--session-resume-grace-secs <SECS>` | Master hold window (`RUSTY_GRID_SESSION_RESUME_GRACE_SECS`, `[worker].session_resume_grace_secs`) | Upper bound in seconds on how long running tasks keep executing across a master disconnect (`0` disables session resumption on this worker, [design 0046](design/0046-master-durability.md)) |
| `--sandbox-base-dir <DIR>` | `<TMPDIR or temp dir>/rusty_grid-<euid>/sandboxes` on Unix (private mode `0700`, [design 0021](design/0021-private-default-sandbox-base.md)) and `%TEMP%\rusty_grid\sandboxes` on Windows (`RUSTY_GRID_SANDBOX_BASE_DIR`, `[worker].sandbox_base_dir`) | Base directory for isolated task execution sandboxes (used as given when set explicitly on Unix; created with a protected owner-only DACL and checked at start-up and per task on Windows, [design 0021](design/0021-private-default-sandbox-base.md)) |
| `--task-priority <PRIORITY>` | `below-normal` (`RUSTY_GRID_TASK_PRIORITY`) | OS scheduling priority for task child processes: `normal`, `below-normal`, or `idle` |
| `--isolation <LEVEL>` | `off` (`RUSTY_GRID_ISOLATION`, `[worker].isolation`) | OS-level confinement of task processes ([design 0033](design/0033-os-level-task-isolation.md)): `off`; `fs` (a task writes only its own sandbox and cannot read the owner's home, other sandboxes, the blob cache or the shared temp areas; the Rust toolchain is read-only); `fs+net` (`fs` plus no network sockets). A confined task gets an allowlisted environment (`PATH`, `LANG`, `LC_*`, `TERM`, `TZ`, `USER`, `LOGNAME`, `SHELL`, `COLORTERM`, `NO_COLOR`, `DEVELOPER_DIR`, `SDKROOT`, `RUSTUP_TOOLCHAIN`, its own `env`, the `RUSTY_GRID_*` task variables), `RUSTUP_HOME` and `CARGO_HOME` pinned to the host's, and `HOME` and the temp variables inside its sandbox. macOS (`sandbox-exec`), Linux (Landlock for files, `seccomp` for sockets, `io_uring` and `TIOCSTI`, a private network namespace under `fs+net` when the host allows user namespaces; needs Linux 5.13+ with Landlock enabled, `x86_64` or `aarch64`, and the worker refuses to start otherwise; signals to the worker are only blocked from Linux 6.12), and Windows (`FEAT-3c`: per-attempt AppContainer profile `oxideswarm.task.<worker8>.<run_token>`, custom capability SID `oxideswarm.toolchain` granted on toolchain roots at worker start-up and recorded in `~/.oxideswarm/windows_acl_grants.txt` for `windows/revoke-isolation-acls.ps1`, `WinCapabilityInternetClientSid` + `WinCapabilityPrivateNetworkClientServerSid` under `fs` and zero network capabilities under `fs+net`, and a per-task private Desktop `ox_desk_<pid>_<run_token>`). A confined Linux task cannot create `AF_UNIX` sockets (ssh-agent, `docker.sock` and the D-Bus bus are out of reach; `socketpair` works) or use the kernel keyring and, under `fs+net`, no socket at all (the start-up log says whether a private network namespace is also available). `$CARGO_HOME/config.toml` is readable to tasks: keep registry tokens in `credentials.toml`. The worker also refuses to start when the cluster secret comes from `OXIDESWARM_SECRET` or `--secret`: on macOS a task running as the worker's user can read the environment and command line of every process of that user, so use `--secret-file`, `OXIDESWARM_SECRET_FILE` or the default file. Advertised as the reserved `iso:<level>` tag. What a confined task cannot do on each OS, and why Docker needs a worker with `--isolation off`, is in [Is it safe?](guides/is-it-safe.md#what-a-confined-task-cannot-do-in-plain-words) |
| `--isolation-read-dir <DIR>` | none (`RUSTY_GRID_ISOLATION_READ_DIRS`, `[worker].isolation_read_dirs`) | Allow confined tasks (`--isolation fs\|fs+net`) read-only access to an external runtime directory such as a Python environment, CUDA toolkit, or model directory outside the worker's Rust toolchain (`--allow-read-dir` alias; repeatable; OS path-list separated (`:` on Unix, `;` on Windows) in the environment variable). Refused at start-up if the path is empty, is the user home or an ancestor, overlaps a secret/key/SSH/sandbox/workspace/Cargo/OxideSwarm state directory, or uses a symlink or Windows junction ([design 0074](design/0074-external-runtime-allowlist-and-gpu-workloads.md)). Does not affect `--isolation off` |
| `--keep-sandboxes` | `false` (`RUSTY_GRID_KEEP_SANDBOXES`, `[worker].keep_sandboxes`) | Retain task sandbox directories after execution for debugging (skips both per-task teardown and the worker start-up leftover-sandbox sweep; a later worker start on the same `--sandbox-base-dir` without `--keep-sandboxes` sweeps any unlocked retained `<task_id>` directories) |
| `--blob-cache-mb <MB>` | `2048` (`RUSTY_GRID_BLOB_CACHE_MB`, `[worker].blob_cache_mb`) | Megabytes of task input/output blobs cached in `<sandbox_base_dir>/cache/blobs` |
| `--output-limit-mb <MB>` | `1024` (`RUSTY_GRID_OUTPUT_LIMIT_MB`, `[worker].output_limit_mb`) | Maximum megabytes of output files one task may return |
| `--workspaces` | `false` (`RUSTY_GRID_WORKSPACES`, `[worker].workspaces`) | Enable persistent named workspaces on this worker ([design 0039](design/0039-agent-workspaces.md)): opens the workspace store at start-up (refusing to start if the root fails the private-directory checks) and advertises `ProtocolCapabilities::WORKSPACES` (`feat:workspaces`) |
| `--workspace-root <PATH>` | `<cache dir>/oxideswarm/workspaces` (`$XDG_CACHE_HOME` or `~/.cache` on Linux, `~/Library/Caches` on macOS, `%LOCALAPPDATA%` on Windows; `RUSTY_GRID_WORKSPACE_ROOT`, `[worker].workspace_root`) | Root directory of the persistent named workspace store |
| `--workspace-limit-mb <N>` | `20480` (`RUSTY_GRID_WORKSPACE_LIMIT_MB`, `[worker].workspace_limit_mb`) | Per-workspace disk quota in MiB (minimum `1`); a workspace exceeding this limit after a run logs a warning to the task's `stderr` and is evicted first when idle |
| `--max-workspaces <N>` | `8` (`RUSTY_GRID_MAX_WORKSPACES`, `[worker].max_workspaces`) | Maximum number of persistent workspaces kept on disk before idle least-recently-used eviction (minimum `1`) |
| `--standby-master` | `false` (`RUSTY_GRID_STANDBY_MASTER`, `OXIDESWARM_STANDBY_MASTER`, `[worker].standby_master`) | Opt-in standby handover target (design 0131 D6, protocol 13): advertises `ProtocolCapabilities::STANDBY_MASTER` (`feat:standby-master`) only on OXS-AUTH v3 member sessions, accepts `MasterMessage::PrepareTakeover`, and auto-starts `oxideswarm master` on reboot when `handover.json` is `active` and `store.lock` is free. Can never be enabled remotely |
| `--standby-state-dir <DIR>` | `[master].state_dir` or `~/.oxideswarm/master-state` (`[worker].standby_master_state_dir`) | Master state directory used by `--standby-master` for takeover and reboot recovery |
| `--standby-listen <ADDR>` | `[master].listen` or `0.0.0.0:8088` (`RUSTY_GRID_STANDBY_LISTEN`, `OXIDESWARM_STANDBY_LISTEN`, `[worker].standby_master_listen`) | Master grid listen address used when `--standby-master` takes over |
| `--no-portal` | `false` (`RUSTY_GRID_NO_PORTAL`, `[worker].no_portal`) | Disable the worker standby HTTP redirect portal on `:8080` (`127.0.0.1:8080` when targeting a loopback master, `0.0.0.0:8080` otherwise) |
| `--wire-codec <CODEC>` | `bincode` (`RUSTY_GRID_WIRE_CODEC`, `[worker].wire_codec`) | Wire format codec: `bincode` or `json` |
| `--insecure` | `false` (`RUSTY_GRID_INSECURE`, `[worker].insecure`) | Allow connecting to a remote, `auto`, or P2P master without a cluster secret |
| `--rendezvous <URL>` | `OXIDESWARM_RENDEZVOUS`, `RUSTY_GRID_RENDEZVOUS` | `http://HOST[:PORT][/PATH]` URL of Tier 3 HTTP rendezvous registry for cross-subnet discovery (`https://` is refused upfront; use a reverse proxy for TLS) |
| `--control-socket <PATH>` | `$XDG_RUNTIME_DIR/oxideswarm/[<name>.]control.sock`, `$OXIDESWARM_HOME/[<name>.]control.sock`, or `~/.oxideswarm/[<name>.]control.sock` (`\\.\pipe\oxideswarm-<user>-<name>` on Windows; `<name>` defaults to `default` when unnamed; `RUSTY_GRID_CONTROL_SOCKET`, `OXIDESWARM_CONTROL_SOCKET`) | Local same-user control socket or Windows named pipe for `oxideswarm worker pause\|resume\|status\|limits` (`crates/worker/src/control.rs`, [design 0113](design/0113-contributor-controls.md) D2). Both `<user>` (`USERNAME`, fallback `user`) and `<name>` are sanitized to ASCII `[A-Za-z0-9._-]`; `OXIDESWARM_HOME` sets the Unix fallback directory (`$OXIDESWARM_HOME/[<name>.]control.sock`) and Windows `rusty-grid.toml` location while Windows pipes remain `\\.\pipe\oxideswarm-<user>-<name>`. Without `--name`, `--control-socket` or a name from the environment or config, the CLI uses the one `<name>.control.sock` (or `oxideswarm-<user>-<name>` pipe) it finds; with several it lists them and asks for `--name`. Same-user enforcement: Unix uses a mode `0600` socket inside a mode `0700` non-symlink directory with `peer_cred` UID verification; Windows uses owner-only DACL `D:P(A;;GA;;;OW)`, `reject_remote_clients`, and client-side `GetNamedPipeServerProcessId` SID matching. Framing: one tagged JSON line per connection, capped at `8 KiB` each way, `5 s` I/O timeout, and at most `16` concurrent connections. The CLI on Unix must use the same `OXIDESWARM_HOME` as the worker (the USB kit service sets `OXIDESWARM_HOME=$ROOT/home`) or pass `--control-socket`. On Unix, if the default socket path exceeds `SUN_LEN - 1` (`103` bytes on macOS/BSD, `107` on Linux), both worker and CLI automatically fall back to a private `0700` path under `/tmp/oxs-<uid>/` keyed to the preferred directory; an explicit `--control-socket` or `RUSTY_GRID_CONTROL_SOCKET` exceeding that limit is refused with an error naming the limit |
| `--local-max-cpu-pct <P>`, `--hours "<SPEC>"`, `--max-task-hours-per-day <H>`, `--no-tasks-on-battery`, `--no-tasks-on-metered`, `--no-gpu-tasks`, `--hold-ends-tasks`, `--keep-awake`, `--no-keep-awake` | Contributor Resource Limits table below | Contributor resource limits (`NET-9b`, [design 0113](design/0113-contributor-controls.md) D1/D2) and keep-awake-while-working (`PWR-4`, `Q115`) |

##### Contributor Resource Limits (NET-9b, design 0113 D1)
| Flag / Config Key | Default / Env / `[worker]` Key | Description |
| :--- | :--- | :--- |
| `--local-max-cpu-pct <P>` | unset (`RUSTY_GRID_LOCAL_MAX_CPU_PCT`, `[worker].local_max_cpu_pct`) | Hold new tasks while host CPU utilization averaged over 30 s exceeds `P` (`1..=100`); complements the master's host CPU threshold. Excludes the worker's own task process trees (`subtract_worker_tree_cpu_pct`), suppresses samples for `20 s` after task start (capped at `2×` = `40 s` for newly spawned descendants) while holding an active CPU hold until fresh samples arrive, and requires the 30 s average to drop `10` percentage points below `P` (`CPU_RELEASE_HYSTERESIS_PCT = 10.0`, or `<= 0%` when `P <= 10`) before releasing (`crates/worker/src/limits.rs`) |
| `--hours "<SPEC>"` | unset (`RUSTY_GRID_HOURS`, `[worker].hours`) | Weekly execution schedule in local wall-clock time (e.g. `"mon-fri 18:00-08:00; sat-sun 00:00-24:00"`, comma days such as `mon,wed,fri`, wrap-around ranges like `fri-mon`, or bare `HH:MM-HH:MM`; trailing `;` is rejected); outside the schedule the worker holds new tasks |
| `--max-task-hours-per-day <H>` | unset (`RUSTY_GRID_MAX_TASK_HOURS_PER_DAY`, `[worker].max_task_hours_per_day`) | Maximum cumulative task run time per local calendar day in hours (`(0, 24]`), reset at local midnight |
| `--no-tasks-on-battery` | `false` (`RUSTY_GRID_NO_TASKS_ON_BATTERY`, `[worker].no_tasks_on_battery`) | Hold new tasks while running on battery power (`GetSystemPowerStatus` on Windows; `/sys/class/power_supply` or `pmset` on Unix). Ignored with a startup warning when `RUSTY_GRID_NO_BATTERY` disables battery probing (`crates/cli/src/cli_app/worker.rs`) |
| `--no-tasks-on-metered` | `false` (`RUSTY_GRID_NO_TASKS_ON_METERED`, `[worker].no_tasks_on_metered`) | Hold new tasks while the OS reports a metered connection (Windows `INetworkCostManager` via COM, Linux NetworkManager `Metered`; where unavailable, logs once at start that it cannot tell and treats the network as unmetered; on macOS it has no effect and the worker says so at start-up) |
| `--no-gpu-tasks` | `false` (`RUSTY_GRID_NO_GPU_TASKS`, `[worker].no_gpu_tasks`) | Refuse GPU tasks (`Task rejected by worker: no gpu tasks`) while continuing to accept CPU tasks |
| `--hold-ends-tasks` | `false` (`RUSTY_GRID_HOLD_ENDS_TASKS`, `[worker].hold_ends_tasks`) | Also hand back already-running tasks when an automatic limit (battery, metered network, hours, daily cap) triggers a hold; a CPU hold never ends running tasks (thrash risk, [design 0113](design/0113-contributor-controls.md) D2.3) |
| `--keep-awake` / `--no-keep-awake` | `true` (`RUSTY_GRID_KEEP_AWAKE`, `[worker].keep_awake`, tray toggle `"Keep awake while working"`) | Prevent OS idle sleep **only** while at least one task is running (`active_tasks > 0`) **and** the host is on mains power (`PWR-4`, owner decision `Q115` 2026-12-07). Never holds on battery or when idle, never sets `ES_DISPLAY_REQUIRED`, never blocks lid-close or user-initiated sleep, and never modifies OS power plans. Windows uses a dedicated thread calling `SetThreadExecutionState(ES_CONTINUOUS \| ES_SYSTEM_REQUIRED)` (power source via `GetSystemPowerStatus`), macOS uses `IOPMAssertionCreateWithName(PreventUserIdleSystemSleep)` (power source via in-process IOKit `IOPSGetProvidingPowerSourceType`), and Linux acquires a `systemd-logind` `Inhibit("idle", ..., "block")` FD over D-Bus (power source via `/sys/class/power_supply`, ignoring peripheral `scope=Device` batteries and degrading cleanly when `logind` is absent); each backend releases on idle, battery switch, pre-sleep, or exit; toggleable live via `oxideswarm worker limits set keep_awake <true\|false>` or the tray Limits menu |

Daily task-hours state: automatic limits re-evaluate every `10 s` (`LIMITS_EVAL_INTERVAL`), immediately on `worker limits set`, and when a task finishes (`crates/worker/src/client.rs`, `crates/worker/src/limits.rs`). With `--max-task-hours-per-day` the worker keeps the used hours of the local day in a private file (mode `0600` on Unix; owner-only DACL via `crates/core/src/private_file.rs` on Windows) in the state directory (the parent directory of `--config` / `RUSTY_GRID_CONFIG`, else `$OXIDESWARM_HOME` or `~/.oxideswarm`): `daily-budget.<name>.json` for a worker started with `--name` (`identity::sanitize_name`), `daily-budget.json` otherwise. It is not keyed by the worker id, so the used hours survive a restart; two unnamed workers under one state directory share it, so give each its own `--name`. The worker refuses to start when its initial limits are invalid, and waits up to `3 s` (`HOST_PROBE_TIMEOUT`) for the first battery and metered probe before it registers.

Note: Refusal strings sent back to the master use generic category reasons only (`"on battery"`, `"metered network"`, `"outside allowed hours"`, `"daily task-hours cap reached"`, `"host cpu above limit"`) and never expose the contributor's schedule or location.

##### Worker Sleep Resilience (`PWR-1` to `PWR-4`, [design 0121](design/0121-worker-sleep-resilience.md), Implemented)
- **Disconnect & sleep detection (`BUG-53`, `PWR-1` to `PWR-3`, no wire change):** Workers detect silent peers via monotonic `IoClock` (`crates/worker/src/heartbeat.rs:225`), preserve tasks during brief disconnects via `SESSION_RESUME` (`crates/worker/src/client/session.rs:1837`), serialize cancel/re-assign teardown (`BUG-53`, PR `#628`), detect system wake via wall-clock (`SystemTime`) vs monotonic (`Instant`) drift (`PWR-2`, PR `#636`, covered by the `PWR-1` sleep simulation harness `#635`), and listen for unprivileged OS pre-sleep events (`PWR-3`; Windows `PowerRegisterSuspendResumeNotification`, macOS `IORegisterForSystemPower`, Linux logind `PrepareForSleep`) to send `WorkerMessage::Disconnecting { reason: "system sleep" }` after bounded task drain/checkpoint flush.
- **Keep awake while working (`PWR-4`, owner decision `Q115` 2026-12-07, PR `#645` / `#650`):** Unprivileged idle-sleep assertion (`--keep-awake` / `--no-keep-awake`, `RUSTY_GRID_KEEP_AWAKE`, default **on**; Windows `SetThreadExecutionState` without `ES_DISPLAY_REQUIRED`, macOS `IOPMAssertionCreateWithName`, Linux logind `Inhibit("idle")`) held only while `active_tasks > 0` on mains power, never on battery, never blocking lid-close or user-initiated sleep.

#### `oxideswarm submit` Flags
| Flag / Alias | Default / Env / Config | Description |
| :--- | :--- | :--- |
| `--master <ADDR\|auto\|TICKET>` | `127.0.0.1:8088` (`OXIDESWARM_MASTER`, `RUSTY_GRID_MASTER_ADDR`, `RUSTY_GRID_MASTER`, `[submit].master`, `[submit].p2p_ticket`) | Master grid port address (`HOST:8088`, bare `HOST`, `auto`, or an iroh P2P connection ticket) |
| `--relay-url <URL>` | n0 public relays (`RUSTY_GRID_RELAY_URL`, `[submit].relay_url`, `[client].relay_url`) | Custom `https://` iroh relay URL for client P2P connections (`RelayMode::Custom` on `presets::Minimal`; refused without `https://`, with `user:password` credentials, or when `RUSTY_GRID_P2P_MINIMAL` is enabled, [design 0049](design/0049-custom-relay.md)) |
| `--type <TYPE>` (alias `--task-type`) | `generic` | Task type: `command` (`generic`), `shell`, `compile`, `gpu`, `3d`, or `autorig` |
| `--command <CMD>` | — | Executable name or shell snippet to run on the worker |
| `-- <ARGS>...` | — | Trailing command arguments passed to `--command` |
| `--cores <N>` | `1` | Minimum CPU cores required on the assigned worker |
| `--ram-mb <MB>` (alias `--ram`) | `0` | Minimum RAM in megabytes required on the assigned worker |
| `--vram-mb <MB>` (alias `--vram`) | `0` (unset) | Minimum GPU VRAM in megabytes required on the assigned worker (implies `--gpu` when `> 0`). For `--type 3d`, omitting `--vram-mb` applies preset VRAM defaults (`fast` = `2048` MB, `standard` = `4096` MB, `high` = `6144` MB) whenever `--gpu` is set or `--quality high` is used on non-`sdf` engines, while `--engine sdf` and non-`--gpu` `fast`/`standard` defaults remain `0` MB (CPU-eligible); `submit` emits a non-blocking `stderr` warning if no connected worker satisfies the effective VRAM requirement ([design 0105](design/0105-3d2-vram-blender-routing.md)) |
| `--gpu` | `false` | Require a worker that advertises a GPU |
| `--timeout-secs <SECS>` | `60` (`1800` with `--workspace`; `[submit].timeout_secs`) | Per-task execution timeout in seconds |
| `--wait-secs <SECS>` | `tasks * timeout_secs + 5` | Whole-run client wait budget in seconds when `--wait` or `--matrix` is active (`tasks` is `placeable_count` for `--matrix`, `1` otherwise; `BUG-36`, [design 0101](design/0101-matrix-fanout.md)) |
| `--max-retries <N>` | Master default | Maximum execution retries for this task |
| `--wait` | `false` (implied by `--output` and `-o`) | Wait synchronously for task completion and print output, adding the D5 summary lines (`Tasks:` and `Waited:` / `Sum of task times:`) next to `Execution Time`; summarizes the submitted task only and stops before any `--verify` replicas run ([design 0059](design/0059-first-users.md)) |
| `--follow` | `false` | Stream live task `stdout` and `stderr` chunks while the task executes via the opt-in `"live-output"` task extension on protocol `11+` workers (implies `--wait`; cannot be combined with `--matrix` or `--verify`; `Ctrl+C` sends best-effort `CancelTask` and exits `130`). Clean live streams avoid re-printing raw `TaskResult` stdout/stderr at exit; `--json` emits NDJSON chunk events followed by the result JSON object using chunk-boundary-safe lossy UTF-8 decoding. Because worker tasks run with piped stdio (`CREATE_NO_WINDOW` on Windows, no PTY), runtimes such as Python, MSVC CRT `stdio`, and Rust `BufWriter` block-buffer `stdout` (typically `4 KiB`) unless the task flushes explicitly (for example `python -u` or `flush=True`) (design 0109) |
| `--json` | `false` | Emit submission/result output as JSON (waited runs include `waited_ms`, `task_time_sum_ms`, and `machines`, covering the submitted task only before any `--verify` replicas run) |
| `--os <OS>` | — | Pin to worker OS: `macos` (`mac`, `darwin`, `osx`), `windows` (`win`), `linux`, `android` |
| `--arch <ARCH>` | — | Pin to worker CPU architecture: `x86_64` (`amd64`, `x64`), `aarch64` (`arm64`) |
| `--worker <NAME\|ID>` | — | Pin to a specific worker by name (case-insensitive) or UUID prefix |
| `--require-tag <TAG>` | Repeatable | Require a worker carrying this user tag (`worker --tag`; reserved prefixes such as `opt:` and `speed:` are refused) |
| `--require-tool <TOOL>` | Repeatable | Require a worker that advertises this host tool (`tool:<name>`, probed at start-up: `cargo`, `rustc`, `git`, `python`; `python` tries `python` then `python3` and requires `Python 3.` output, skipping `%LOCALAPPDATA%\Microsoft\WindowsApps` on Windows and `/usr/bin/python3` or `/usr/bin/git` on macOS when `xcode-select -p` fails, [design 0110](design/0110-tools-on-kit-machines.md)) |
| `--require-isolation <LEVEL>` | — | Require a worker confined at least at `fs` or `fs+net` (`worker --isolation`); the constraint is `require:iso=<level>`, met when the worker's `iso:` tag is at that level or above (`off < fs < fs+net`; a worker without the tag counts as `off`) |
| `--source <PATH[:SANDBOX]>` (alias `--source-dir`) | Repeatable | Compile tasks: Rust source file or Cargo crate directory to compile (`cargo build --offline` when `Cargo.toml` is present, else `rustc`) |
| `--stdin-file <PATH>` | — | Command tasks: send a local file (at most 32 MiB) as standard input; to run a multi-line script, use `--script-file` |
| `--script-file <PATH>` | — | Shell tasks: send a local script file (at most 32 MiB) to execute. Use it for multi-line scripts: the file travels as is, so nothing needs quoting or escaping in PowerShell 5.1 or `cmd.exe` (`submit --type shell --script-file job.sh --wait`; add `--interpreter python3` for a Python script) |
| `--interpreter <PROG>` | `sh` / `cmd.exe` | Shell tasks: run the script with `<PROG>` (e.g. `python3`, `bash`) |
| `--env <KEY=VALUE>` | Repeatable | Set an environment variable in the task process |
| `--input <LOCAL[:SANDBOX]>` (alias `--file`) | Repeatable | Stage a local file or directory into the worker's task sandbox (deduplicated via blob store) |
| `--workspace <NAME>` | — | Run the task inside a persistent named workspace (`[a-z0-9][a-z0-9._-]{0,63}`) on a `--workspaces` worker (mutually exclusive with `--input`) |
| `--sync <DIR>` | Current directory (`.` when `--workspace` is set) | Local directory to sync into `--workspace` before execution |
| `--no-sync` | `false` | Run inside `--workspace` as it already exists on the worker without syncing local files |
| `--cwd <REL>` | Workspace root | Relative working directory inside `--workspace` for `--command` tasks |
| `--workspace-max-files <N>` | `100000` | Maximum file count scanned when syncing a `--workspace` source tree |
| `--workspace-max-mb <MB>` | `2048` | Maximum total megabytes scanned when syncing a `--workspace` source tree |
| `--output <PATTERN>` (alias `--expected-output`) | Repeatable | Glob/path pattern of sandbox files to collect after execution (implies `--wait`) |
| `--output-dir <DIR>` | Current directory | Local directory where collected `--output` files are written |
| `--verify <N>` | — | After the task completes, run it again on `N` other connected workers that match its placement (each pinned with `require:worker=<id>`) and compare the declared outputs by BLAKE3. The replicas run only on workers with the operating system and CPU architecture of the worker that ran the first copy, since one deterministic program can give different results on two systems (design 0089 D6). Prints `verified` or `mismatch` (the differing files and workers) and exits `4` on a mismatch; `--json` adds a `verify` object (`status`, `workers`, `differing`). Needs `--output` or `--verify-file`, not `--worker`; fewer than `N` matching workers or a failed replica is an error (exit 1). Client side only (no wire change; design 0089 D3). Only for deterministic tasks: a non-deterministic task will report a mismatch. The D5 run summary (`Tasks:`, `Waited:`, `waited_ms`, `task_time_sum_ms`, `machines`) covers the first submitted task only and does not count `--verify` replicas. The MCP `submit` tool takes `verify` and `verify_file` |
| `--verify-file <PATH>` | — | With `--verify`: compare only this sandbox file (for example a `checksums.sha256` the task writes) byte for byte instead of every declared output; it is collected even without `--output` |
| `--verify-any-system` | Off | With `--verify`: let the replicas run on matching workers with another operating system or CPU architecture; the MCP `submit` tool takes `verify_any_system` |
| `--cache` | `false` | Opt in to the master content-addressed action cache (`CACHE-1`, [design 0100](design/0100-action-cache.md)). Requires declared inputs (`--input`, `--file`, or a synced `--workspace`, never `--no-sync`), cannot be combined with `--verify`, and prints `Cached: yes` on a cache hit (`--json` includes `"cached": true\|false`). Tasks that read the network, clock, randomness, or undeclared host paths can receive stale cached results |
| `--matrix <KEY=V1,V2>` | Repeatable | Fan out the task over the Cartesian product of `KEY=V1,V2,...` axes (implies `--wait`; cannot be combined with `--verify` or `-o`/`--output-asset`). Placement keys: `os`, `arch`, `worker`, `iso`, `tool`, `tag` (`tag` and `tool` may repeat); `Command` and `ShellScript` tasks also accept `env:<VAR>`. Pre-flight `ListWorkers` reports unfulfillable cells as `unplaced` without hanging, shared `--input` and `--workspace` trees upload once, and `--output` files save to `<output_dir>/<cell_slug>/` ([design 0101](design/0101-matrix-fanout.md)) |
| `--max-matrix-cells <N>` | `64` (max `256`) | With `--matrix`: maximum expanded Cartesian cells allowed per submission |
| `--repeatable` | `false` | Mark the task safe to re-run speculatively (`opt:repeatable` in `Task::tags`, MCP `repeatable`): if a non-workspace attempt runs past `10 s` and past `3x` the fastest matching worker's `SpeedBook` average, the reaper assigns one extra copy on an idle matching worker (capped at `max(1, total_cluster_slots / 10)`), keeps the first clean result, and cancels the sibling ([design 0060](design/0060-speed-aware-placement.md)) |
| `--matrix-dim <N>` | `64` | GPU tasks: square matrix dimension $N \times N$ (up to `8192` on physical GPU, `2048` on simulated GPU) |
| `--work-group-size <N>` | `16` | GPU tasks: compute shader workgroup tile edge length |
| `--prompt <TEXT>` | — | 3D generation tasks: text prompt describing the mesh to synthesize |
| `--image <IMAGE_PATH>` | — | 3D generation tasks: input image path (PNG, JPEG, WebP) |
| `--quality <QUALITY>` | `standard` | 3D generation quality preset: `fast`, `standard`, or `high` (non-`sdf` `high` defaults to `6144` MB VRAM on the scheduler; `fast`/`standard` with `--gpu` default to `2048`/`4096` MB) |
| `--engine <ENGINE>` | `auto` | 3D generation engine: `auto`, `sdf` (CPU procedural SDF), or `triposr` (Python `engines/generative_3d/entrypoint.py`) |
| `--export-texture` | `true` | 3D generation tasks: bake PBR UV texture maps into the output `.glb` |
| `--no-export-texture` | `false` | 3D generation tasks: disable texture map generation |
| `--input-mesh <MESH_PATH>` | — | Auto-rigging tasks: input mesh file (`.glb`, `.gltf`, or `.obj`, detected from magic bytes with UTF-8 BOM/whitespace handling; the built-in Rust engine accepts `.glb`/`.obj` and rejects `.gltf` with an error pointing to `--preferred-provider blender`; a GLB with an index past the last vertex, a partial triangle or a non-finite position is refused) |
| `--rig-preset <PRESET>` | `biped` | Auto-rigging skeletal preset: `biped` (15 joints), `quadruped` (19 joints), or `generic` (5 axial joints); empty or unknown values are refused upfront |
| `--embed-animations <ANIMATIONS>` | — (empty on CLI; `idle,walk,turnaround` in API default) | Comma-separated animation clips to embed: `idle`, `walk`, `turnaround`; empty entries or unknown clip names are refused upfront |
| `--preferred-provider <PROVIDER>` | `builtin` (omitted / `None`) | Auto-rigging provider: `builtin` (pure-Rust skinning), `auto` (try Blender, fall back to built-in Rust on non-cancel/non-timeout failure or missing binary), or `blender` (routes only to `has_blender` workers via preflight/scheduler and fails explicitly if Blender is missing or fails, with no silent fallback); empty or unknown values are refused upfront |
| `-o`, `--output-asset <OUTPUT_PATH>` (alias `--glb-output`) | — | Destination path to write the generated or rigged `.glb` asset |
| `--insecure` | `false` (`RUSTY_GRID_INSECURE`, `[submit].insecure`) | Allow submitting to a remote, `auto`, or P2P master without a cluster secret |

#### Inspection, MapReduce, Doctor, Secret, Mode & MCP Subcommands
| Subcommand | Flags / Aliases | Description |
| :--- | :--- | :--- |
| `oxideswarm submit` | See [`oxideswarm submit` Flags](#oxideswarm-submit-flags) | Submit a single task or `--matrix` fan-out |
| `oxideswarm shard` | `--count <N>`, `--build-once`, `--build-once-mode <MODE>`, `--build-source <DIR>`, `--junit-out <PATH>`, `--junit-glob <PATTERN>` (default `**/junit*.xml`), `--output-dir <DIR>`, `--fail-fast`, `--json`, `--master <ADDR\|auto\|TICKET>`, `--relay-url <URL>`, `--insecure`, `--type <TYPE>` (alias `--task-type`), `--shell`, `--command <PROG>`, `--script-file <PATH>`, `--interpreter <PROG>`, `--stdin-file <PATH>`, `--cores <N>`, `--ram-mb <MB>` (alias `--ram`), `--vram-mb <MB>` (alias `--vram`), `--gpu`, `--timeout-secs <SECS>`, `--wait-secs <SECS>`, `--max-retries <N>`, `--repeatable`, `--os <OS>`, `--arch <ARCH>`, `--worker <NAME\|ID>`, `--require-isolation <LEVEL>`, `--require-tag <TAG>`, `--require-tool <TOOL>`, `--env <KEY=VALUE>`, `--input <LOCAL[:SANDBOX]>` (alias `--file`), `--output <PATTERN>` (alias `--expected-output`), `--workspace <NAME>`, `--sync <DIR>`, `--no-sync`, `--cwd <REL>`, `--workspace-max-files <N>` (default `100000`), `--workspace-max-mb <MB>` (default `2048`), `-- <ARGS>...` | Fan out a command, shell script, or Rust `--build-once` suite across `N` (`1..=256`) parallel shards (per-shard default `--timeout-secs` `300`, or `1800` with `--build-once` / `--workspace`; was `60` before `BUG-36`; `--timeout-secs` is only the per-task worker timeout, and `--wait-secs` is the separate whole-run client wait budget, defaulting to `max(1, builders + shards) * max(1, timeout_secs) + 5` seconds, shared by the builders and the shards; the default budget ignores master-side retries, so a run can report `timed_out (wait budget)` while the master still retries, and a large run's default budget can be long (for example `256` shards at `1800` s), so pass `--wait-secs` to bound it) with 1-based `OX_SHARD_INDEX`/`OX_SHARD_TOTAL`, `slots:`-weighted Smooth Weighted Round-Robin spreading through soft `prefer:worker=<id>` tags (ignored while that worker is busy or gone), `--fail-fast` cancellation, `--junit-out` XML merging, and per-`(os, arch)` `--build-once` staging (`--build-once-mode auto|cargo|nextest`, default `auto`: uses `cargo-nextest` archive staging via `OXIDESWARM_BUILD_ONCE_ARCHIVE` when workers advertise `tool:cargo-nextest*`, otherwise builds once with standard `cargo test --no-run --message-format=json`, ships only the compiled test binaries and pure-`std` runner as content-addressed `Task::inputs` blobs, and shards the enumerated test list across all workers on that `(os, arch)` without requiring `cargo-nextest` or even `cargo` on shard workers; `--workspace` is mutually exclusive with `--build-once` and `--input` and serializes on one worker; [design 0103](design/0103-ax2-sharded-runs.md), [sharded-runs guide](guides/sharded-runs.md)) |
| `oxideswarm status` | `--master <ADDR\|auto\|TICKET>`, `--relay-url <URL>`, `--task-id <UUID>` (alias `--task`), `--workers`, `--json`, `--insecure` | Query cluster summary metrics (counting `cancelled_tasks` apart from `failed_tasks` in protocol 11+), a specific task's status (`--task-id`), or connected workers (`--workers`) |
| `oxideswarm workers` | `--master <ADDR\|auto\|TICKET>`, `--relay-url <URL>`, `--json`, `--insecure` | List connected workers with OS/arch, cores, RAM, GPU, tags (including master-computed `speed:<factor>` from `SpeedBook` over shared keys and `opt:usable-vram-mb=<MB>` for live usable GPU memory — updated on idle re-registration for discrete NVIDIA GPUs and via heartbeat `ram_available_mb` for unified memory — also exposed as `speed` and `usable_vram_mb` in `workers --json`, `status --json`, and `WorkerUiInfo::speed_factor` on `/api/status` and the dashboard, [design 0060](design/0060-speed-aware-placement.md), [design 0067](design/0067-multi-node-llm-serving-and-admission.md), and `state:paused` while under a contributor-pause hold-back: `60 s` initial hold-back doubling per consecutive pause refusal up to `10 min`, cleared on session reconnect or a non-refusal task result; `--no-gpu-tasks` holds back only GPU assignments and keeps `state:connected`; `crates/master/src/registry.rs`), and running task counts |
| `oxideswarm workspaces` | `--master <ADDR\|auto\|TICKET>`, `--relay-url <URL>`, `--json`, `--insecure` | List the master's workspace affinity map (`name`, `worker`, `last_used_utc`; lists the master's affinity map only, not the workspaces stored on workers, which needs W2b) |
| `oxideswarm result <ID>` | `<ID>`, `--master <ADDR\|auto\|TICKET>`, `--relay-url <URL>`, `-w` / `--wait`, `--json`, `--output-dir <DIR>`, `--insecure` | Fetch stdout/stderr, exit code, and output blobs for task `<ID>` (cached hits print `Cached: yes` and set `"cached": true` in `--json`) |
| `oxideswarm logs <TASK_ID>` | `<TASK_ID>`, `--master <ADDR\|auto\|TICKET>`, `--relay-url <URL>`, `-f` / `--follow`, `--tail <LINES>`, `--tail-bytes <BYTES>`, `--json`, `--insecure` | Inspect or follow live `stdout`/`stderr` chunks for task `<TASK_ID>` via `SubscribeTaskOutput` (`--tail` and `--tail-bytes` are mutually exclusive; `Ctrl+C` detaches locally and exits `130` without cancelling the remote task). Falls back transparently to `GetTaskResult` when the task ran on a `v11` worker, omitted `"live-output"`, live buffering is disabled, or the `30 s` post-terminal grace window expired (design 0109) |
| `oxideswarm cancel <ID>` | `<ID>`, `--master <ADDR\|auto\|TICKET>`, `--relay-url <URL>`, `--json`, `--insecure` | Cancel a queued or running task `<ID>` and terminate its worker process tree |
| `oxideswarm mapreduce` | `--master <ADDR\|auto\|TICKET>`, `--relay-url <URL>`, `--input <FILE_OR_TEXT>` (required, repeatable), `--mapper <NAME_OR_SCRIPT>` (default `word_count`), `--map-cmd <CMD>`, `--reducer <NAME_OR_SCRIPT>` (default `sum`), `--reduce-cmd <CMD>`, `--chunks <N>` (default `4`), `--timeout-secs <SECS>` (default `60`, `[submit].timeout_secs`), `--json`, `--insecure` | Partition inputs across workers, run built-in (`word_count`, `line_count`, `identity` / `sum`, `count`, `max`, `min`, `concat`), local script (`--mapper` / `--reducer`), or worker command (`--map-cmd` / `--reduce-cmd`) stages |
| `oxideswarm doctor` | `--master <ADDR\|auto\|TICKET>`, `--relay-url <URL>`, `--expect-workers <N>` (default `1`), `--probe-timeout-secs <SECS>` (default `60`), `--gpu-dim <N>` (default `512`), `--spread-tasks <N>`, `--skip-gpu`, `--skip-spread`, `--skip-throughput`, `--json`, `--insecure` | End-to-end cluster verification across C1 (master reachable), C2 (worker count; emits `WARN` `"worker is paused (state:paused); skipping active probes"` for each paused worker without failing `doctor`), C3 (pinned echo per active worker), C4 (shell script per active worker), C5 (GPU GEMM probe per active GPU worker), C6 (multi-worker spread across active workers), C7 (link kind: warns for a relayed worker) and C8 (an 8 MiB blob moved to each direct/TCP active worker, or 1 MiB as a warning with rate for a relayed worker, MB/s). Paused workers (`state:paused`) are skipped by active C3–C6 and C8 probes, and an in-flight probe refused by a paused worker is reported as `WARN` rather than `FAIL` (`crates/cli/src/doctor.rs`). The worker table has a `LINK` column (`direct`, `relay`, `tcp` plus the round-trip time) |
| `oxideswarm secret generate` | `--out <PATH>`, `--force` | Generate a 256-bit random cluster secret file (`0600` permissions; default `~/.oxideswarm/cluster.secret`) |
| `oxideswarm secret show` | `--dashboard-token` | Print the resolved 64-char hex cluster secret, or the derived dashboard admin bearer token (`--dashboard-token`) |
| `oxideswarm secret join-token` | `--master <HOST:PORT>`, `--p2p-ticket <TICKET>`, `--p2p-ticket-file <PATH>` | Print a join token (`oxs1-join:...`: the master address, an optional P2P ticket and the cluster secret, with an integrity tag) to stdout, with a warning on stderr. The token is as sensitive as the secret. Without `--master`, the `[master] listen` of the config file is used unless it is a wildcard |
| `oxideswarm invite` | `--roles <ROLES>` (default `worker`), `--uses <N>` (default `1`), `--expires <DURATION>` (default `24h`), `--no-approval`, `--code`, `--master <HOST:PORT\|TICKET>`, `--p2p-ticket <TICKET>`, `--p2p-ticket-file <PATH>`, `--relay-url <URL>`, `--list`, `--revoke <ID>`, `--json`, `--insecure` | Create an OXS-AUTH v3 machine enrollment invite (`oxs1-invite:<base64url payload>.<check>`, [design 0051](design/0051-machine-identity-and-invites.md)), pair interactively on the LAN via a short one-time code (`--code`, [design 0052](design/0052-short-code-pairing.md)), list stored invites (`--list`), or revoke an invite (`--revoke <ID>`). An invite that grants `admin` always requires approval and allows 1 use; `--code` always creates a single-use approval-required invite capped at 10 minutes |
| `oxideswarm members list` | `--master <HOST:PORT\|TICKET>`, `--relay-url <URL>`, `--json`, `--insecure` | List enrolled OXS-AUTH v3 cluster members (`id`, `name`, `roles`, `public_key`, `enrolled_at`, `last_seen`, `via_invite`) |
| `oxideswarm members pending` | `--master <HOST:PORT\|TICKET>`, `--relay-url <URL>`, `--json`, `--insecure` | List live pending enrollment requests with their requested roles, remote address, and invite contention count (human output omits the 6-digit pairing code and master key fingerprint so the admin obtains `--code` and optional `--fingerprint` from the joining machine; `--json` includes `master_fingerprint`) |
| `oxideswarm members approve` | `<PENDING_ID>`, `--code <NNNNNN>`, `--fingerprint <XXXX-XXXX-XXXX-XXXX>`, `--master <HOST:PORT\|TICKET>`, `--relay-url <URL>`, `--json`, `--insecure` | Verify the 6-digit pairing code (`--code <NNNNNN>`) and optional 16-hex-character master key fingerprint (`--fingerprint <XXXX-XXXX-XXXX-XXXX>`) shown on the joining machine and approve a pending enrollment request by ID (or unique prefix), deducting one invite use and adding the member to `members.json` |
| `oxideswarm members reject` | `<PENDING_ID>`, `--master <HOST:PORT\|TICKET>`, `--relay-url <URL>`, `--json`, `--insecure` | Reject a pending enrollment request without deducting an invite use |
| `oxideswarm members revoke` | `<NAME\|ID>`, `--master <HOST:PORT\|TICKET>`, `--relay-url <URL>`, `--json`, `--insecure` | Remove an enrolled member from `members.json` by ID (or unique hex prefix) and record its public key in `revoked_keys` |
| `oxideswarm members rename` | `<NAME\|ID> <NEW_NAME>`, `--master <HOST:PORT\|TICKET>`, `--relay-url <URL>`, `--json`, `--insecure` | Rename an enrolled member in `members.json` |
| `oxideswarm members release-worker` | `<WORKER_ID>`, `--master <HOST:PORT\|TICKET>`, `--relay-url <URL>`, `--json`, `--insecure` | Release a stopped worker's ID claim from `v2_worker_seq` and member ownership in `members.json` (refuses a live connected worker) so an enrolled v3 member can register with the same persisted named `worker_id` under `--auth both` |
| `oxideswarm members owner` | `[<NAME\|ID>]`, `--clear`, `--offline`, `--state-dir <DIR>`, `--json` | Local-only command run at the machine of the master to list (`oxideswarm members owner`), set (`oxideswarm members owner <NAME\|ID>`, up to 2 enrolled `admin` devices), or clear (`oxideswarm members owner --clear <NAME\|ID>`) `owner_keys` in `members.json` (design 0130 D2). Uses no wire message: writes private `<state_dir>/owner.request` consumed on the running master's reaper tick, and fails if no running master answers (pass `--offline` only when the master is stopped to update `members.json` directly). Once an owner is set, creating an `admin` invite, approving an `admin` enrollment, and revoking or renaming an `admin` require an owner key or the master machine's own key (other admins, v2 cluster-secret clients, and the dashboard are refused; loopback `members`, `invite`, and `usb create` commands on the master machine use its own `node.key` before falling back to a default `cluster.secret` unless `--secret` / `--secret-file` / `--master-key` was given); owners can never be revoked or renamed from afar (not even by another owner), and the last `admin` can never be revoked (`"enrol another admin first"`). `members.json` stays schema version `1` with optional `owner_keys`; an older master ignores `owner_keys` and drops it at its next write |
| `oxideswarm handover give` | `--state-dir <DIR>`, `--blob-dir <DIR>`, `--p2p-key-file <PATH>`, `--listen <ADDR>`, `--host <HOST>`, `--stop-timeout-secs <SECS>` (default `15`) | Hand an existing durable master (queue, results, referenced blobs, `action_cache.json`, `members.json`, and cluster keys `master_noise.key`, `cluster.secret`, `master_key.bin`) over to another machine via a one-time SPAKE2 short code (`oxs-handover-*`, single-guess burn rule) and an encrypted `0x04` AEAD data channel. Deliberately has no `--yes` flag: always displays 6 check digits and asks `[y/N]` before keys leave. Stops a live master cleanly via `<state_dir>/handover.request`, verifies the new master's port before committing `handover.json` (`role: moved`) and a blocking `0xFFFF_FFFF` header in `snapshot.bin`, after which the old master process becomes the handover signpost (design 0127, [move-the-master guide](guides/move-the-master.md)) |
| `oxideswarm handover take` | `[CODE]`, `--finish`, `--state-dir <DIR>`, `--host <HOST:PORT>`, `--listen <ADDR>` (default `0.0.0.0:8088`), `--advertise-addr <HOST:PORT>`, `--no-start`, `--replace`, `--p2p-key-file <PATH>` | Receive a master handover staged into `<state_dir>.incoming-<epoch>`, verify BLAKE3 blob digests and confirm the destination's `node.key` is not in `revoked_keys`, rename the old master's `local-host` admin entry to avoid collision, and start the new master in the same process once committed (or print the start command with `--no-start`). Refuses existing cluster state/keys unless `--replace` is given (renaming aside, never deleting). `--finish` completes a staged handover after checking the old port when the old machine became unreachable at commit (design 0127, [move-the-master guide](guides/move-the-master.md)) |
| `oxideswarm handover status` | `--state-dir <DIR>`, `--json` | Show the handover `role` (`active`, `incoming`, or `moved`), `epoch`, `moved_to` addresses, any `.incoming-*` staging directories, and (on a moved signpost) the worker IDs recorded in `handover_seen.json` (up to `4,096` entries; design 0127) |
| `oxideswarm handover cancel` | `--state-dir <DIR>` | Clean up an uncommitted handover (`handover.request` and `.incoming-*` staging directories) on either side; refuses an already-committed `role: moved` directory (use `handover retire` instead; design 0127) |
| `oxideswarm handover retire` | `--state-dir <DIR>`, `--p2p-key-file <PATH>` | After confirmation (`[y/N]`), delete cluster keys (`master_noise.key`, `master_key.bin`, `cluster.secret`), `members.json`, snapshots (`snapshot.bin`, `snapshot.moved-*.bin`), journal, cache, and blobs on a `role: moved` old master while keeping this machine's own `node.key` (design 0127) |
| `oxideswarm join` | `--code <CODE>`, `--pair-host <HOST:PORT>`, `--invite-file <PATH>`, `--confirm-on-stdin`, `--replace-secret`, `--replace-master`, `--expect-workers <N>` (default `0`), `--no-doctor` | With `--code <CODE>` (optional `--pair-host <HOST:PORT>` when broadcasts are blocked), discover the inviting machine on UDP `8087`, run SPAKE2, receive the encrypted invite, send `PairPendingNotice` back after `EnrollPending`, and confirm `[y/N]` on stdin ([design 0052](design/0052-short-code-pairing.md)). With `--invite-file <PATH>`, decrypt a passphrase-protected `invite.oxs` file from a v1 USB setup kit with an invisible passphrase prompt (`[y/N]` + optional 6-digit pairing check, [design 0053](design/0053-usb-setup-kit.md)). Otherwise read an invite (`oxs1-invite:...`, [design 0051](design/0051-machine-identity-and-invites.md)) or a shared-secret join token (`oxs1-join:...`, [design 0048](design/0048-join-token.md)) from **standard input** (piped, or pasted at a no-echo prompt on a terminal; any positional argument is refused without echo). For an invite, `join` requires a controlling terminal (`stdin` when interactive, or `/dev/tty` on Unix and `CONIN$` on Windows when the invite is piped in via e.g. `pbpaste \| oxideswarm join`) to read the `[y/N]` confirmation, unless `--confirm-on-stdin` is explicitly passed by an interactive desktop wrapper such as `oxideswarm-tray` (which reads line 1 as the credential, displays the flushed fingerprint/pairing prompt, and reads line 2 as `[y/N]`): for `--no-approval` invites it flushes pending terminal input, prints the pinned master fingerprint and code-execution warning (without a pairing code), and asks `[y/N]` before opening any connection; for approval-required invites it connects with OXS-AUTH v3 purpose `enroll` and the pinned `master_key`, prints the 6-digit pairing check, master fingerprint, and warning, waits for admin approval (`ENROLLED`) and user confirmation (`[y/N]`), and confirms on the stream within 120 s. Only after confirmation does `join` write `~/.oxideswarm/node.key` and `master_key` in `~/.oxideswarm/rusty-grid.toml` and run the checks its roles allow (a worker-only member runs read-only checks; `doctor` task probes require `client`; when migrating a stopped named worker from v2 to v3 under `--auth both`, an admin runs `oxideswarm members release-worker <WORKER_ID>` so it keeps its persisted `worker_id`). For a join token, `join` saves the secret at mode `0600` (Windows: owner-only ACL) and the master address in `~/.oxideswarm/rusty-grid.toml` and runs `doctor` |
| `oxideswarm usb create` | `<DIR>`, `--machines <N>` (alias `--uses`, default `1`), `--expires <DURATION>` (default `7d`, up to `30d`, or `48h` with `--no-approval`), `--roles <ROLES>` (default `worker`; `admin` refused), `--workspaces`, `--gpu`, `--archives <DIR>` (alias `--from-dir`), `--download`, `--release <VERSION>`, `--no-autostart`, `--isolation <MODE>` (`off` or `fs`), `--no-approval`, `--passphrase-stdin`, `--replace`, `--master <HOST:PORT>`, `--p2p-ticket <TICKET>`, `--p2p-ticket-file <PATH>`, `--relay-url <URL>`, `--insecure` | Write a v1 passphrase-encrypted USB setup kit into `<DIR>/OxideSwarm` containing `invite.oxs` (Argon2id + ChaCha20-Poly1305 encrypted OXS-AUTH v3 invite), `kit.json`, verified `archives/SHA256SUMS` (local `--archives` or HTTPS `--download`), and cross-platform installers/uninstallers (`install.sh`, `install.ps1`, click-to-run wrappers, [design 0053](design/0053-usb-setup-kit.md)); legacy `packaging/usb/make_kit.sh` also accepts `--toolset full|<comma-list>` and `--tools-dir <DIR>` to bundle SHA-256-pinned private Windows developer tools (`python`, `rust`, `mingw`, `git` from `packaging/usb/tools.lock` + `tools/NOTICE.txt`), and `packaging/usb/install.ps1` accepts `-Tools` / `-NoTools` ([design 0110](design/0110-tools-on-kit-machines.md)) |
| `oxideswarm mode [MODE] [ACTION]` | `[MODE]` (`test`, `dev`, `doc`, `research`), `[ACTION]`, `-a` / `--action-opt <ACTION>`, `--iterations <N>` (default `5`), `--port <PORT>` (`RUSTY_GRID_DASHBOARD_PORT`; without `--port`, `dev status` probes `.dev_cluster.json` then `8080`), `-i` / `--interactive`, `--json` | Run or inspect workflow modes (`test`, `dev`, `doc`, `research`) or open the interactive menu (`--interactive`) |
| `oxideswarm plan check` | `--plan <PATH>` (default `.oxideswarm/plan.toml` in the repository root: the nearest parent holding `.git`, else the current directory; an explicit relative path is relative to the current directory), `--json` | Validate the shared team plan (`.oxideswarm/plan.toml`): unknown dependencies, dependency cycles, overlapping `owned_paths` between concurrent active tasks, task ids that are not valid git ref components (no `..`, no trailing `.` or `.lock`) or differ only by ASCII case, and unknown profile placement tags or matrix axes ([design 0111](design/0111-team-plan-leases-and-verify-gate.md)). Limits: the plan must be a regular file (a symbolic link, FIFO or device is refused) of at most `256 KiB` (`262144` bytes) with at most `200` tasks. Exit code `0` when the plan loads and has no diagnostics, `1` for any diagnostic or load error. `--json` prints `{"ok": bool, "path": string, "tasks": N, "profiles": N, "diagnostics": [{"kind", "message", "task_id"?, "profile"?}]}`; when the file cannot be loaded, `tasks` and `profiles` are absent and `kind` is `plan_unreadable`, `plan_too_large` or `plan_invalid_toml`; other kinds are `invalid_project`, `invalid_profile`, `unknown_profile_tag`, `invalid_task`, `duplicate_task_id`, `unknown_dependency`, `unknown_profile`, `dependency_cycle`, `invalid_owned_path`, `overlapping_owned_paths` |
| `oxideswarm plan status` | `--plan <PATH>`, `--repo <DIR>` (default: the repository root of the current directory), `--base <REF>`, `--json` | Render the compact team snapshot (at most `30` lines) from the plan on the base branch (`[project].base`, or `--base`), git lease refs (`refs/oxideswarm/lease/<task>`), contract hashes, and recent base commits; the working-tree `.oxideswarm/plan.toml` is used only when the base branch has none, and an explicit `--plan` file is used as is ([design 0111](design/0111-team-plan-leases-and-verify-gate.md) D2). Exit code `0` on success, `1` on any error. `--json` prints the snapshot: `plan_source` (`base <ref>:<path>`, `working tree <path>`, `file <path>` or `HEAD <path>`), `text`, `line_count`, `base`, `base_sha`, `contracts`, `tasks` (`id`, `state`, `touches_contract`, `summary`), `active_leases`, `recent_merges`. Bounds: at most `200` task entries, `200` lease entries and `50` `owned_paths` per lease, and every free-text field (task `id` and `summary`, lease `holder`, `person`, `branch`, `last_failure`, `last_fingerprint`, contract paths, merge subjects) is at most `200` characters, ending in `...` when cut; lease commit messages over `16 KiB` are ignored |
| `oxideswarm plan claim` | `<TASK_ID>`, `--holder <AGENT_ID>`, `--person <PERSON>`, `--remote <REMOTE>` (default `origin`), `--base <REF>`, `--plan <PATH>`, `--repo <DIR>`, `--branch <BRANCH>` (default `team/<task-id>`), `--worktree-root <DIR>`, `--no-worktree`, `--ttl-minutes <MINS>` (default `45`), `--json` | Atomically claim `refs/oxideswarm/lease/<task-id>` via create-only `git push` (or `--force-with-lease` takeover after expiry) after verifying dependencies are `done` and `owned_paths` do not overlap active leases, and create an isolated worktree ([design 0111](design/0111-team-plan-leases-and-verify-gate.md)) |
| `oxideswarm plan renew` | `<TASK_ID>`, `--holder <AGENT_ID>`, `--remote <REMOTE>` (default `origin`), `--repo <DIR>`, `--expected-oid <OID>`, `--ttl-minutes <MINS>` (default `45`), `--json` | Extend an active task lease ref on the remote via a strictly fast-forward `git push` from the holder's current lease commit ([design 0111](design/0111-team-plan-leases-and-verify-gate.md)) |
| `oxideswarm plan release` | `<TASK_ID>`, `--holder <AGENT_ID>`, `--remote <REMOTE>` (default `origin`), `--repo <DIR>`, `--force`, `--json` | Delete `refs/oxideswarm/lease/<task-id>` on the remote via `--force-with-lease` CAS deletion ([design 0111](design/0111-team-plan-leases-and-verify-gate.md)) |
| `oxideswarm plan check-diff` | `<RANGE>`, `--task <TASK_ID>`, `--plan <PATH>`, `--repo <DIR>`, `--base <REF>`, `--json` | Verify that every file changed in git diff `<RANGE>` matches the task's `owned_paths` in `.oxideswarm/plan.toml` ([design 0111](design/0111-team-plan-leases-and-verify-gate.md)) |
| `oxideswarm plan unblock` | `<TASK_ID>`, `--by <PERSON>`, `--note <TEXT>`, `--remote <REMOTE>` (default `origin`), `--repo <DIR>`, `--json` | Human action clearing a circuit-breaker block on `refs/oxideswarm/lease/<task-id>` after 3 consecutive identical verify failures ([design 0111](design/0111-team-plan-leases-and-verify-gate.md)) |
| `oxideswarm plan pr-body` | `--task <TASK_ID>`, `--plan <PATH>`, `--repo <DIR>`, `--base <REF>`, `--remote <REMOTE>` (default `origin`), `--record <PATH>` (repeatable), `--branch <BRANCH>`, `--summary <TEXT>`, `--require-fresh`, `--json` | Render the Markdown pull request body from `.oxideswarm/plan.toml` and `.oxideswarm/verify/<task>.json`; marks the table `STALE` (and exits non-zero under `--require-fresh`) when the verified base commit differs from the base branch tip ([design 0111](design/0111-team-plan-leases-and-verify-gate.md)) |
| `oxideswarm plan done` | `<TASK_ID>`, `--plan <PATH>`, `--repo <DIR>`, `--remote <REMOTE>` (default `origin`), `--json` | Mark a merged task `done` in `.oxideswarm/plan.toml` (preserving comments) and delete `refs/oxideswarm/lease/<task-id>` on the remote so dependent tasks become claimable ([design 0111](design/0111-team-plan-leases-and-verify-gate.md)) |
| `oxideswarm verify` | `--task <ID>`, `--profile <NAME>` (repeatable, a subset run), `--plan <PATH>` (explicit local override), `--repo <DIR>` (default current directory), `--base <REF>`, `--master <ADDR\|auto\|TICKET>` (default `127.0.0.1:8088`), `--relay-url <URL>`, `--insecure`, `--timeout-secs <SECS>` (default `1800`, per-task), `--wait-secs <SECS>` (optional whole-run wait budget, uploads included; default `placeable_cells * timeout_secs + 5`), `--workspace-max-files <N>` (`RUSTY_GRID_WORKSPACE_MAX_FILES`), `--workspace-max-mb <MB>` (`RUSTY_GRID_WORKSPACE_MAX_MB`), `--remote <REMOTE>` (default `origin`), `--agent <AGENT_ID>`, `--max-verifies-per-hour <N>` (default `20`, `OXIDESWARM_MAX_VERIFIES_PER_HOUR`), `--hub-dir <DIR>` (`OXIDESWARM_AGENT_HUB`), `--json` | Fail-closed verify gate. The base ref (`--base`, else the worktree plan's `[project].base`) is resolved with `git rev-parse --verify --end-of-options <ref>^{commit}` (a ref starting with `-` is refused) and the plan is read from that base commit (`git show <commit>:.oxideswarm/plan.toml`, at most `256 KiB`), never trusted from the worktree: the run fails when the worktree plan differs from the base plan in the task's `owned_paths` or `verify`, or in a profile the run uses (merge the plan change first). `--plan` (MCP `plan_path`) is an explicit override that skips the base read and marks the report `plan_source: "explicit"`. Enforces active lease block & per-agent hourly verify cap, checks `owned_paths` against `git diff --name-only <base>...HEAD` plus the working tree (failing when git cannot produce either list), syncs the worktree (committed or dirty) to worker workspaces named from the project, the task id and a short hash of the exact id, runs the task's `[profile.<name>]` checks across matrix/shard cells (preferring direct links), reduces diagnostics/libtest/nextest errors into at most `4096` bytes of JSON, trips the lease circuit breaker & notifies the task's person at 3 consecutive identical failures, and persists `.oxideswarm/verify/<task>.json`. The `commit` label is `<HEAD>` or `<HEAD>+dirty-<12 hex of the uploaded tree's manifest id>`. A subset run (`--profile`, MCP `profiles`) reports `partial: true` and the `skipped_profiles`; a task with `verify = []` reports `ok: false` with `reason: "no_verify_profiles"` (nothing was verified); the report always carries `plan_source` (`base` or `explicit`) and `base` (12 hex digits). `--timeout-secs` sets each cell's per-task execution timeout; `--wait-secs` sets the whole-run client wait budget (uploads included) and defaults to `placeable_cells * timeout_secs + 5` via `resolve_run_wait_secs` (without an explicit `--wait-secs`, workspace uploads get at least `300` s of their own). The record file is advisory and can be forged by anyone with write access to the worktree: TEAM-5 must re-verify on the latest base, not trust it ([design 0111](design/0111-team-plan-leases-and-verify-gate.md)) |
| `oxideswarm mcp` | `--master <ADDR\|auto\|TICKET>`, `--relay-url <URL>`, `--workspace-max-files <N>` (default `100000`), `--workspace-max-mb <MB>` (default `2048`), `--insecure` | Run the Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio (negotiates `"2026-07-28"` with `capabilities.tasks` (`tasks/get`, `tasks/result`, `tasks/cancel`, `tasks/list`, and task-augmented `tools/call` for single-task `submit`) when the client requests `"2026-07-28"` and declares `capabilities.tasks` as an object or `true`, otherwise falls back to `"2024-11-05"` with `{ "tools": {} }` and synchronous progress notifications; [design 0109](design/0109-ax3-live-output-and-mcp-tasks.md) `AX-3a`; adds `AX-3b` protocol `12` `task_logs` tool, `submit.live_output` opt-in, and `4 KiB` / `80`-line lossy UTF-8 live `tail` excerpts on running `submit`/`task_result` responses; task-augmented `tools/call` requires `params.task` to be a JSON object, is supported only for single-task `submit`—rejecting all other tools and `submit` with `matrix` or `verify` with `INVALID_PARAMS`—forces `wait: false` / strips `wait_ms`, and returns `CreateTaskResult` (`{ task: { taskId, status: "working", statusMessage, pollInterval: 500 } }`); `tasks/get` maps OxideSwarm `Queued`/`Assigned`/`Running`/`Retried` -> `"working"`, `Completed` -> `"completed"`, `Failed`/`TimedOut` -> `"failed"`, `Cancelled` -> `"cancelled"` and returns `{ taskId, status, statusMessage, state, pollInterval: 500 }`; `tasks/result` accepts `taskId` (or `task_id`), optional `wait_ms` (`1..=120000`, default `30000`), and optional `output_dir` (confined to server working directory) / `max_output_bytes` (inheriting values recorded on task-augmented `submit`), honors `notifications/cancelled`, and annotates the `ToolCallResult` with `_meta["io.modelcontextprotocol/related-task"].taskId`; `tasks/cancel` cancels or reports true terminal status (`INVALID_PARAMS` if unknown); `tasks/list` returns `{ tasks: [...] }` scoped to tasks submitted in the current session up to the `4096`-entry cap and omits tasks aged out of master retention; every tool in `tools/list` carries MCP `annotations`: a `title` and the hints `readOnlyHint`, `destructiveHint`, `idempotentHint` and `openWorldHint`; read-only: `status`, `workers`, `task_logs`, `workspaces`, `plan_snapshot`; destructive: `submit`, `shard`, `cancel`, `task_release`, and `task_result` (with `output_dir` it downloads the output files into that directory and replaces files of the same name); not idempotent: `submit`, `shard`, `task_claim`, `task_renew`, `verify` (each `verify` call counts against the hourly cap and records the attempt on the lease ref); `openWorldHint` is `true` only for `submit`, `shard` and `verify`, which run caller-chosen commands on workers; the hints help a client decide what to confirm and are not a security boundary; `submit` accepts optional `cache` — incompatible with `verify`, requires declared inputs or synced workspace; `submit` and `task_result` accept bounded `wait_ms` (`1..=120000`, implying `wait: true` and taking precedence over `wait_secs`/`timeout_secs`; rejected with `INVALID_PARAMS` outside `1..=120000`, with `wait: false`, or on `submit` together with `matrix`; single-task `submit` with `wait: true` defaults to a `30000` ms `Q55` slice capped by `timeout_secs + 5` unless `wait_ms` or `wait_secs` is set, and `task_result` with `wait: true` defaults to `30000` ms unless `wait_ms`, `wait_secs`, or `timeout_secs` is set, returning `{ task_id, status: "running", state, timed_out: true }` promptly when still active) and completed payloads include `"cached"` plus `waited_ms`, `task_time_sum_ms`, and `machines` covering the submitted task only, before any `verify` replicas run; `submit` also accepts `matrix` and `max_matrix_cells` for client-side multi-target fan-out, returning per-cell records and marking unplaced cells upfront via `ListWorkers`, with `wait_secs` acting as the whole-run wait budget defaulting to `placeable_cells * timeout_secs + 5`; `shard` fans out `1..=256` parallel shards with `OX_SHARD_INDEX`/`OX_SHARD_TOTAL`, `build_once`, `build_once_mode` (`"auto"`, `"cargo"`, or `"nextest"`), `fail_fast`, per-shard `timeout_secs` defaulting to `300` (`1800` with `build_once`/`workspace`), (was `60` before `BUG-36`), `wait_secs` as the whole-run budget defaulting to `max(1, builders + shards) * max(1, timeout_secs) + 5` seconds (no longer an alias of `timeout_secs`: a caller that passed only `wait_secs=N` now gets the default per-shard timeout plus an `N`-second budget; the default ignores master-side retries, so a run can report `timed_out (wait budget)` while the master still retries, and a large run's default can be long, for example `256` shards at `1800` s, so pass `wait_secs` to bound it; an explicit `wait_secs` of `shard` or a `matrix` includes the uploads, and without it file transfers get at least `300` s of their own), and `junit_out` XML merging, with `files`, `workspace`, `output_dir`, `build_source`, and `junit_out` confined inside the server working directory without `..` or symlinks; for a task submitted in the same session, `task_result` measures `waited_ms` from that session's `submit` call to the `task_result` reply, so it includes caller time between calls and increases on repeat queries, and returns `null` when that session did not submit the task—for example after an MCP restart, from another client, or after entry eviction; `plan_snapshot` returns the compact `<= 30`-line team wave snapshot (the plan on the base branch, else the working tree; at most `200` tasks, text fields at most `200` characters, see `oxideswarm plan status`) from `.oxideswarm/plan.toml` and `refs/oxideswarm/lease/<task>` within the server working directory; `task_claim`, `task_renew`, and `task_release` manage `refs/oxideswarm/lease/<task>` task leases and confined worktrees; `verify` syncs the worktree into worker workspaces, executes task profiles, and returns `<= 4096`-byte compact failure JSON (arguments: `task` (a plan task id), `profiles` (at most `32` names of at most `64` characters; a subset run is reported `partial`), `plan_path`, `repo_dir`, `base` (not starting with `-`), `remote` (default `origin`), `agent`, `timeout_secs` (`1` to `86400`, per-task), `wait_secs` (`1` to `86400`, optional whole-run wait budget including uploads, defaulting to `placeable_cells * timeout_secs + 5`); a client cancellation (`notifications/cancelled`) stops the run and its grid tasks; see `oxideswarm verify` for the fail-closed rules); [design 0059](design/0059-first-users.md), [design 0100](design/0100-action-cache.md), [design 0101](design/0101-matrix-fanout.md), [design 0103](design/0103-ax2-sharded-runs.md), [design 0109](design/0109-ax3-live-output-and-mcp-tasks.md), [design 0111](design/0111-team-plan-leases-and-verify-gate.md), [MCP guide](guides/mcp-client-setup.md), [sharded-runs guide](guides/sharded-runs.md)) |
| `oxideswarm rendezvous` | `--listen <ADDR>` (default `127.0.0.1:8090`, `OXIDESWARM_RENDEZVOUS_LISTEN`), `--port-file <PATH>`, `--max-leases <N>` (default `256`), `--max-ttl-secs <SECS>` (default `3600`), `--allow-unsigned`, `--insecure`, `--secret <HEX>`, `--secret-file <PATH>` | Run the standalone Tier 3 HTTP rendezvous registry ([design 0066](design/0066-usable-rendezvous-discovery.md)). Serves multiple clusters isolated by deterministic Ed25519 `lease_key` slots (`X-OxideSwarm-Lease-Auth` required on read) without holding cluster secrets unless `--secret` or `--secret-file` is passed explicitly; refuses unsigned non-loopback binds without `--insecure` |
| `oxideswarm worker pause` | `--until <WHEN>`, `--reason <TEXT>`, `--control-socket <PATH>`, `--name <NAME>`, `--json` | Pause a running local worker immediately over its same-user control endpoint, killing running task process trees within 5 s and handing them back uncharged (`state:paused` hold-back on master; `crates/worker/src/control.rs`, [design 0113](design/0113-contributor-controls.md) D2/D3). `--until <WHEN>` accepts positive relative durations (`<N>s`, `<N>m`, `<N>h`, `<N>d`, case-insensitive), local 24-hour `HH:MM` (rolls to tomorrow if `<= now`), or a future RFC 3339 timestamp (`parse_pause_until`). `--name` and `--control-socket` work either before (`oxideswarm worker --name <NAME> pause`) or after the subcommand (`subcommand flag > parent worker flag > RUSTY_GRID_CONTROL_SOCKET / OXIDESWARM_CONTROL_SOCKET`, or `RUSTY_GRID_WORKER_NAME / RUSTY_GRID_NAME > [worker].name > single-endpoint auto-discovery`, `crates/cli/src/cli_app/worker.rs`). Exit codes: `0` on success; `1` on invalid arguments/deadline, ambiguous multi-worker discovery, IPC connection/timeout failure, or `ControlResponse::Error` (also with `--json`, never `6`) |
| `oxideswarm worker resume` | `--control-socket <PATH>`, `--name <NAME>`, `--json` | Clear a contributor pause on a running local worker and trigger an immediate master reconnect to lift hold-back (`crates/worker/src/control.rs`, [design 0113](design/0113-contributor-controls.md) D2/D3). Accepts `--name` / `--control-socket` before or after the subcommand with the same target precedence as `worker pause`. Exits `0` on success or `1` on discovery, IPC, or `ControlResponse::Error` failures (also with `--json`, never `6`) |
| `oxideswarm worker status` | `--control-socket <PATH>`, `--name <NAME>`, `--json` | Query the local `running`/`held`/`paused` state, generic `reason`, local limit `detail` (`ControlStatusSnapshot.detail`, printed as `detail=...`), pause deadline (`paused_until_epoch_ms`), active task count, configured limits, config path, and any control-server error over the local control endpoint (`crates/worker/src/control.rs`, `crates/cli/src/cli_app/worker.rs`, [design 0113](design/0113-contributor-controls.md) D2). Accepts `--name` / `--control-socket` before or after the subcommand; exits `0` on success or `1` on discovery, IPC, or `ControlResponse::Error` failures (also with `--json`, never `6`) |
| `oxideswarm worker limits get` | `--control-socket <PATH>`, `--name <NAME>`, `--json` | Print the running local worker's active contributor limits configuration and resolved `config_path` (`crates/cli/src/cli_app/worker.rs`, [design 0113](design/0113-contributor-controls.md) D2). Exits `0` on success or `1` on discovery, IPC, or `ControlResponse::Error` failures (also with `--json`, never `6`) |
| `oxideswarm worker limits set` | `<KEY> <VALUE>`, `--control-socket <PATH>`, `--name <NAME>`, `--json` | Validate a contributor limit key (case-insensitive; `-` normalized to `_`: `local_max_cpu_pct` `1..=100`, `hours` `[<day>[-<day>] ]HH:MM-HH:MM[; ...]` supporting comma-separated days and wrap-around ranges while rejecting trailing `;` per `HoursSchedule::parse`, `max_task_hours_per_day` in `(0, 24]`, `no_tasks_on_battery`, `no_tasks_on_metered`, `no_gpu_tasks`, `hold_ends_tasks`), clear optional keys with `none`\|`unset`\|`null`\|`""` (`no_gpu_tasks` and `hold_ends_tasks` accept booleans `true\|1\|yes\|on` / `false\|0\|no\|off` only), and atomically persist under `[worker]` in `--config` / `RUSTY_GRID_CONFIG` / `$OXIDESWARM_HOME/rusty-grid.toml` / `~/.oxideswarm/rusty-grid.toml` (mode `0600` on Unix; in-memory state rolls back if persistence fails; `crates/worker/src/control.rs`, `crates/cli/src/cli_app/worker.rs`). All seven keys take effect immediately on update (`ControlEvent::LimitsUpdated`), re-evaluated every `10 s` and on task completion. Exits `0` on success or `1` on validation, persistence, discovery, or IPC error (also with `--json`, never `6`) ([design 0113](design/0113-contributor-controls.md) D1/D2) |
| `oxideswarm update` | `--check`, `--version <VERSION>`, `--yes`, `--rollback`, `--no-restart`, `--json` | Manually check for, cryptographically verify, and apply an OxideSwarm release update or roll back to `<exe>.previous` (`UPD-1`, [design 0118](design/0118-remote-update.md)). Never runs automatically and always refuses downgrades (`target < current`, even with `--version`). Verifies the compiled-in project ed25519 key over `SHA256SUMS.sig` first (fail-closed until configured per `Q109`/`Q111`), then streams and checks the archive SHA-256 (plus optional `gh attestation verify` on real GitHub), extracts safely in pure Rust (refusing `..`, absolute paths, symlinks, and oversized payloads), runs a `5 s` `<staged_exe> --version` smoke check, swaps atomically while keeping `<exe>.previous`, does the same for the other programs of the archive that stand beside it (`oxideswarm`, `rusty-grid`, `ox-mode`; releases after `0.5.1`), and restarts detected services (`launchd`, `systemd`, the Windows service) and, on Windows, a master or worker that `oxctl.ps1` started with plain options, unless `--no-restart` is set. With other options it prints the restart command instead. Exit codes: `0` (up to date / updated / rolled back), `1` (general error, declined prompt, non-TTY without `--yes`, or missing `.previous`), `2` (CLI parse error), `10` (`--check` found a newer release), `20` (network/DNS/connect/timeout/HTTP 5xx — safe offline fallback), `21` (signature/hash/downgrade/redirect/size-cap/archive verification failure — fail closed) |

#### `agent-mesh` CLI Subcommands (`crates/agent_mesh`)
| Subcommand | Flags | Description |
| :--- | :--- | :--- |
| `agent-mesh hub` | `-l` / `--listen <ADDR>` (default `127.0.0.1:8088`), `--token <TOKEN>` (`OXIDE_MESH_TOKEN`), `--insecure`, `--grid-master [<ADDR>]` (`OXIDE_GRID_MASTER`), `--grid-connect <HOST:PORT>` (`OXIDE_GRID_CONNECT`, conflicts with `--grid-master`), `--secret <SECRET>` (`OXIDESWARM_SECRET`), `--secret-file <PATH>` (`OXIDESWARM_SECRET_FILE`), `--master-key <HEX>` (`RUSTY_GRID_MASTER_KEY`), `--relay-url <URL>` (`RUSTY_GRID_RELAY_URL`), `--max-active-mb <MB>` (`RUSTY_GRID_MAX_ACTIVE_MB`) | Start the WebSocket/HTTP Agent Mesh Relay Hub, with either an optional embedded Grid Master (`--grid-master`) or a remote client bridge to an already-running Master (`--grid-connect`, requiring joined `oxideswarm worker` nodes), reporting live `/api/nodes` `"grid"` `"online"`/`"offline"` liveness ([design 0104](design/0104-mesh3-remote-master-bridge.md)) |
| `agent-mesh node` (alias `agent`) | `--hub <URL>` (default `ws://127.0.0.1:8088/ws`; supports `wss://`), `--id <ID>`, `--platform <PLATFORM>`, `--no-shell`, `--inbox-dir <DIR>`, `--inbox-max-mb <MiB>` (default `1024`, at least `1`), `--inbox-max-files <N>` (default `10000`, at least `1`), `--token <TOKEN>` (`OXIDE_MESH_TOKEN`), `--tls-ca <PATH>` (`OXIDE_MESH_TLS_CA`) | Connect a persistent agent mesh node to the hub. Every `DataPayload` chunk must carry its SHA-256 (else `DeliveryNack(ERR_PAYLOAD_CORRUPT)`); a multi-chunk transfer must also carry `metadata.total_sha256`, gets `DeliveryAck(chunk_received)` for each chunk but the last, is reassembled within `64 MiB` per transfer, `64` transfers, `128 MiB` in all and a `60 s` idle expiry, and gets one `DeliveryAck(data_received_verified)` only after the whole payload matched its SHA-256 (design 0107). With `--inbox-dir <DIR>` the directory is validated upfront (created with mode `0700` on Unix when missing), the verified payload is written atomically as a mode `0600` file before that receipt, and a payload that would take the directory past `--inbox-max-mb` or `--inbox-max-files` (measured from the directory before each write, so files a reader removes free their share) is refused with `DeliveryNack(ERR_INBOX_FULL)`; a write error answers `DeliveryNack(ERR_PERSIST_FAILED)` |
| `agent-mesh send` | `--hub <URL>`, `--from <ID>`, `--to <ID>`, `-c` / `--command <CMD>`, `-a` / `--args <JSON>`, `--timeout-ms <MS>`, `--token <TOKEN>` (`OXIDE_MESH_TOKEN`), `--tls-ca <PATH>` (`OXIDE_MESH_TLS_CA`) | Dispatch a structured command to a mesh node via the hub |
| `agent-mesh list` | `--hub <URL>`, `--from <ID>`, `--token <TOKEN>` (`OXIDE_MESH_TOKEN`), `--tls-ca <PATH>` (`OXIDE_MESH_TLS_CA`) | Query the catalog of active nodes connected to the hub |
| `agent-mesh data` | `--hub <URL>`, `--from <ID>`, `--to <ID>`, `--payload <TEXT>` / `--payload-file <PATH>` (`-` for stdin), `--timeout-ms <MS>` (default `10000`), `--token <TOKEN>` (`OXIDE_MESH_TOKEN`), `--tls-ca <PATH>` (`OXIDE_MESH_TLS_CA`) | Transmit a data payload (inline UTF-8 via `--payload` or arbitrary binary bytes via `--payload-file <PATH>`, including `-` for raw stdin; above `1 MiB` it is split into `1 MiB` chunks) with SHA-256 verification to a target node. At most `2` chunks are unacknowledged at a time: the next chunk goes out after the target's `DeliveryAck(chunk_received)`. Delivery is reported only for a `DeliveryAck(data_received_verified)` from the target itself that follows its acknowledgement of every earlier chunk; an ACK or NACK from any other node is ignored, a `DeliveryNack` from the target or the hub fails. `--timeout-ms` bounds each wait for the target's next acknowledgement, not the whole transfer. Prints the correlation ID, SHA-256 and chunk count on success, and exits non-zero on missing node, disconnect, `DeliveryNack`, or timeout (design 0107) |

#### `oxideswarm-tray` Contributor Tray App (`crates/tray`, `TRAY-1`, `TRAY-2`, `TRAY-3`, `TRAY-4`)
| Binary | Flags | Description |
| :--- | :--- | :--- |
| `oxideswarm-tray` | `--worker-bin <PATH>`, `--no-spawn`, `--name <NAME>`, `--control-socket <PATH_OR_PIPE>`, `--log-dir <DIR>`, `--poll-interval-ms <MS>` (default `2000`), `--no-fullscreen-pause`, `--fullscreen-resume-delay-secs <SECS>` (default `60`), `--status`, `--json`, `--launchd-install`, `--launchd-uninstall`, `--launchd-start`, `--launchd-stop`, `--launchd-status`, `--launchd-label <LABEL>` (default `com.oxideswarm.tray`), `--launchd-plist-dir <DIR>`, `--membership-status`, `--join-stdin`, `--join-usb-dir <DIR>`, `--join-no-doctor`, `--join-replace-secret`, `--join-replace-master`, `--join-confirm-fingerprint <FINGERPRINT>`, `[-- <WORKER_ARGS>...]` | Start and supervise a local `oxideswarm worker` (unless `--no-spawn` or not yet joined to a cluster), poll its same-user local control endpoint (`OXIDESWARM_HOME` / `~/.oxideswarm`) for `ControlStatusSnapshot` (`connected`, `link_kind`, `master_addr`, `dashboard_url`, `tasks_started`), expose tray controls (`Pause`, `Resume`, `Limits`, `Join from USB kit`, `Join with token or invite...` on macOS, `Open logs`, `Start at Login` on macOS, `Quit`), show macOS menu-bar status badges, and automatically pause while a full-screen application runs on Windows (`TRAY-4`, resuming after `--fullscreen-resume-delay-secs` unless disabled with `--no-fullscreen-pause`). With `--status` (and optional `--json`), queries the running worker once (including `icon_state`, `macos_title`, `status_line`, and `view` in JSON) and exits. With `--membership-status`, reports local membership and discovered USB setup kits; `--join-stdin` pipes a single join token or invite over stdin to `oxideswarm join` without logging it; `--join-usb-dir <DIR>` joins from `invite.oxs` or `join.token` (forwarding `--join-no-doctor` / `--join-replace-secret` / `--join-replace-master`; for non-interactive `--no-approval` v3 invites, `--join-confirm-fingerprint <FINGERPRINT>` pins the expected master key fingerprint before confirming). On macOS, `--launchd-install` / `--launchd-uninstall` / `--launchd-start` / `--launchd-stop` / `--launchd-status` manage a per-user `~/Library/LaunchAgents/<label>.plist` LaunchAgent (overridable via `--launchd-label` and `--launchd-plist-dir`, with `--json` output) ([design 0112](design/0112-tray-app-for-contributors.md)) |

### Network port topology

| Port | Protocol | Component | Role & Port Conflict Guidance |
| :--- | :--- | :--- | :--- |
| **8088** | TCP | Master Grid Coordinator | Primary cluster communication port for worker node registration, heartbeat exchanges, task distribution, and CLI client requests (`submit`, `status`, `workers`, `mapreduce`). Protected by mutual HMAC-SHA256 handshake (`cluster_auth`). |
| **8088** | TCP (WS/HTTP) | Agent Mesh Relay Hub | Default listener for `agent-mesh hub`. **Critical Port Conflict:** The default binding `127.0.0.1:8088` collides with the Master Grid port when co-located on the same physical host. Operators MUST bind the Hub to alternate ports (e.g. `--listen 127.0.0.1:8090`) when co-locating services. |
| **8080** | HTTP | Master Dashboard & Worker Standby | Embedded Axum web server providing cluster telemetry, Prometheus metrics (`/metrics`), live status graphs, task submission, WebSocket streams (`/ws`), and `Admin`-scoped member/invite endpoints (`GET /api/members`, `POST /api/members/{name_or_id}/approve\|reject\|revoke\|rename`, `GET\|POST /api/invites`, `DELETE /api/invites/{id}`). Bound to loopback by default; requires explicit `--web-ui-addr 0.0.0.0:8080` to expose across LAN. Protected by RBAC bearer tokens or derived cluster admin token (`oxs1-dashboard-admin`). When a standalone worker runs without a master on the same port, it binds `127.0.0.1:8080` when targeting a loopback master or `0.0.0.0:8080` otherwise to serve an HTTP 307 redirect to the discovered Master (`worker --no-portal` turns that off). |
| **8089** | UDP | Master Discovery Beacon | When the master listens on a non-loopback address, it binds `0.0.0.0:8089` and broadcasts its cluster address and optional dashboard URL to subnet broadcast (`255.255.255.255:8089`); when the master listens on loopback, it binds that loopback address (`127.0.0.1:8089`), answers local unicast probes only, and does not broadcast. When a cluster secret is present, beacon payloads include HMAC-SHA256 signatures to prevent rogue discovery spoofing. Workers with `--master auto` listen here. |
| **8087** | UDP | Short-Code Pairing & Handover Discovery | Bound only for the lifetime of an active `oxideswarm invite --code` session (at most 10 minutes) or `oxideswarm handover give` session, paired with an ephemeral TCP listener (`<= 4 KiB` frames for pairing, `<= 16 KiB` for handover control). Uses distinct JSON `kind` values (`oxs-pair-query` vs `oxs-handover-query`) and domain-separated SPAKE2 labels (`oxs-pair-*` vs `oxs-handover-*`) with a strict single-guess burn rule ([design 0052](design/0052-short-code-pairing.md), design 0127). |
| **8090** | TCP (HTTP) | Standalone Rendezvous Registry | Default listener for `oxideswarm rendezvous` (`127.0.0.1:8090`; override with `--listen` or `OXIDESWARM_RENDEZVOUS_LISTEN`). Accepts signed `POST /api/rendezvous/register` leases and serves `GET /api/rendezvous/master?key=<hex>` to requests with a valid `X-OxideSwarm-Lease-Auth` signature; a registry with the cluster secret requires both lease signatures, and a lease older than the active one gets `409` (`http://` only; terminate TLS in a local reverse proxy). **Port Note:** `README.md` `agent-mesh hub` examples also show `8090`; bind one to an alternate port when running both on the same host. |
| **8085** | TCP (HTTP) | Cross-Machine Sync Probe | Standalone reachability probe used strictly by `scripts/sync_network` to verify LAN connectivity between nodes using cloud-shared mailboxes. Completely independent of the Rust grid runtime. |
| **8086** | TCP (HTTP, removed) | Former Secret Bootstrap Helper | Previously used by the removed `agent_bridge.py serve-secret` plain-HTTP secret transfer helper (`SEC-4`). No component opens port 8086; cluster secrets must be copied over an authenticated channel (`scp`, `sftp`, `adb push`, or physical media). |

### Environment variables

OxideSwarm resolves configuration through a 4-tier hierarchical engine (`--config <PATH>`, `RUSTY_GRID_CONFIG`, else `~/.oxideswarm/rusty-grid.toml`; working-directory `./rusty-grid.{toml,json}` files are skipped with a `stderr` notice unless explicitly requested):
$$\text{CLI Flags} > \text{Environment Variables} > \text{Configuration File (\textasciitilde/.oxideswarm/rusty-grid.toml)} > \text{Defaults}$$

#### Tier A: Core Authentication & Configuration Engine
| Variable | Component | Purpose |
| :--- | :--- | :--- |
| `OXIDESWARM_SECRET` | Global & Agent Mesh | 64-character hex cluster secret for mutual node authentication (`--secret`) |
| `OXIDESWARM_SECRET_FILE` | Global & Agent Mesh | File path pointing to cluster secret (`--secret-file` on `oxideswarm` and `agent-mesh hub`, mode `0600`; preferred over inline hex) |
| `RUSTY_GRID_MASTER_KEY` | Worker, CLI, MCP & Agent Mesh | Pinned master static X25519 public key (64 hex characters) for OXS-AUTH v3 Noise `IK` authentication (`--master-key` on `oxideswarm` and `agent-mesh hub --grid-connect`, `master_key`, `[worker].master_key`, `[client].master_key`, `[submit].master_key`, `[status].master_key`, [design 0051](design/0051-machine-identity-and-invites.md)) |
| `RUSTY_GRID_CONFIG` | Global | Path to TOML or JSON configuration file (`--config`) |
| `OXIDESWARM_HOME` | Global & Launchers | Base state directory override for `cluster.secret`, `master_key.bin`, `worker_id`, `blobs`, `windows_acl_grants.txt`, and launcher PID/log files (default: `~/.oxideswarm` or `%USERPROFILE%\.oxideswarm`) |
| `RUST_LOG` | Global | Standard `tracing_subscriber::EnvFilter` directive overriding `--verbose` / `--quiet` |

#### Tier B: Master Coordinator & Scheduling
| Variable | Component | Purpose |
| :--- | :--- | :--- |
| `RUSTY_GRID_MASTER_LISTEN` | Master | Primary listen socket address for grid coordinator (`--listen`) |
| `RUSTY_GRID_LISTEN` | Master | Fallback alias for coordinator listen address |
| `RUSTY_GRID_PORT_FILE` | Master | File path where bound TCP port number is written (`--port-file`) |
| `RUSTY_GRID_HEARTBEAT_INTERVAL_SECS` | Master & Worker | Heartbeat interval in seconds (`--heartbeat-interval-secs`; default `3`) |
| `RUSTY_GRID_HEARTBEAT_TIMEOUT_SECS` | Master | Liveness timeout before worker is marked dead (`--heartbeat-timeout-secs`; default `10`) |
| `RUSTY_GRID_REAPER_INTERVAL_SECS` | Master | Frequency of dead-worker reaper evaluation sweeps (`--reaper-interval-secs`; default `1`) |
| `RUSTY_GRID_MAX_HOST_CPU_PCT` | Master | Host CPU % threshold for anti-stuttering backpressure (`--max-host-cpu-pct`; default `85.0`) |
| `RUSTY_GRID_PRESERVE_GPU` | Master | Flag to preserve GPU workers for GPU-specific workloads (`--preserve-gpu`; default `true`) |
| `RUSTY_GRID_FAIL_UNFULFILLABLE_TASKS` | Master | Immediately fail tasks whose required capabilities or placement constraints no registered worker can satisfy (`--fail-unfulfillable-tasks`; default `false`) |
| `RUSTY_GRID_P2P` | Master | Enables Iroh QUIC/DERP P2P WAN endpoint (`--p2p`) |
| `RUSTY_GRID_P2P_TICKET_FILE` | Master | File path where generated P2P ticket string is written (`--p2p-ticket-file`) |
| `RUSTY_GRID_P2P_KEY_FILE` | Master | File path where master P2P identity key is persisted (`--p2p-key-file`) |
| `RUSTY_GRID_EPHEMERAL_KEY` | Master | Forces generation of ephemeral P2P key without file persistence (`--ephemeral-key`) |
| `RUSTY_GRID_RELAY_URL` | Master, Worker, Client & Agent Mesh | Custom `https://` iroh relay URL for P2P endpoints (`--relay-url` on `oxideswarm` and `agent-mesh hub --grid-connect`, `[master].relay_url`, `[worker].relay_url`, `[client].relay_url`, `[submit].relay_url`, `[status].relay_url`; selects `RelayMode::Custom` on `presets::Minimal` and conflicts with `RUSTY_GRID_P2P_MINIMAL`, [design 0049](design/0049-custom-relay.md)) |
| `RUSTY_GRID_P2P_MINIMAL` | Master, Worker, CLI & Agent Mesh | Selects `iroh::endpoint::presets::Minimal` (disabling DERP relay and pkarr/DNS address lookup) in `oxideswarm master`, `oxideswarm worker`, client P2P connections, and `agent-mesh hub --grid-connect` (`1`, `true`, `yes`, or `on`), logging a startup warning ([design 0030](design/0030-mcp-post-reply-cancel-and-p2p-endpoint-lifecycle.md)) |
| `RUSTY_GRID_MAX_QUEUE_SIZE` | Master | Maximum queued or running (non-terminal) tasks held in the queue (`--max-queue-size`; minimum `1`) |
| `RUSTY_GRID_MAX_BATCH_SIZE` | Master | Maximum tasks placed in one scheduling batch (`--max-batch-size`, `[master].max_batch_size`; default `1024`, minimum `1`, [design 0050](design/0050-scale-out-architecture.md)) |
| `RUSTY_GRID_SCHEDULER_POLICY` | Master | Load-balancing policy (`--scheduler-policy`: `weighted`, `least-loaded`, or `round-robin`; default `weighted`) |
| `RUSTY_GRID_SPEED_HOLD_FACTOR` | Master | Speed-aware placement hold-back factor (`--speed-hold-factor`, `[master].speed_hold_factor`: `0` disables D2, otherwise finite `> 1.0`; default `1.5`, [design 0060](design/0060-speed-aware-placement.md)) |
| `RUSTY_GRID_WIRE_CODEC` | Master, Worker, Client & Agent Mesh | Wire format serialization codec (`--wire-codec`: `bincode` or `json`; default `bincode`; invalid values exit `1`) |
| `RUSTY_GRID_DEFAULT_RETRY_MAX` | Master | Default task retry ceiling on failure (`--default-retry-max`; default `3`) |
| `RUSTY_GRID_MAX_RETRIES` | Master | Secondary env var alias for `--default-retry-max` (default task retry ceiling) |
| `RUSTY_GRID_MAX_RETAINED_TASKS` | Master | Maximum count of finished tasks retained in memory (`--max-retained-tasks`; default `10000`) |
| `RUSTY_GRID_MAX_RETAINED_MB` | Master | Maximum megabytes of finished task payloads and output retained (`--max-retained-mb`; default `256`) |
| `RUSTY_GRID_MAX_ACTIVE_MB` | Master & Agent Mesh | Maximum megabytes of active (non-terminal) task payloads held in the queue (`--max-active-mb` on `oxideswarm master` and `agent-mesh hub`; default `256`, minimum `1`) |
| `OXIDESWARM_MAX_LIVE_OUTPUT_MB` | Master | Maximum megabytes of in-memory live task output buffered globally across tasks (`--max-live-output-mb`, `[master].max_live_output_mb`; default `32`, `0` disables live buffering; secondary fallback `RUSTY_GRID_MAX_LIVE_OUTPUT_MB`, design 0109) |
| `RUSTY_GRID_STATE_DIR` | Master | Directory of the durable task queue store (`--state-dir`, `[master].state_dir`; persists `store.lock`, `snapshot.bin`, and `journal.bin` in plaintext with mode `0700`/`0600` on Unix and defaults `--blob-dir` to `<state_dir>/blobs`, [design 0046](design/0046-master-durability.md)) |
| `RUSTY_GRID_SESSION_RESUME_HOLD_SECS` | Master | Seconds the master holds in-flight tasks for a reconnecting worker to adopt via `ResumeSession` (`--session-resume-hold-secs`, `[master].session_resume_hold_secs`; default `30`, `0` disables session resume, [design 0046](design/0046-master-durability.md)) |
| `RUSTY_GRID_BLOB_DIR` | Master | Directory of the blob store of task input and output files (`--blob-dir`; default `<state_dir>/blobs` when `--state-dir` is set, else `~/.oxideswarm/blobs`) |
| `RUSTY_GRID_BLOB_STORE_MB` | Master | Megabytes the blob store holds before evicting least recently used files (`--blob-store-mb`; default `4096`; terminal task output pins cap at half and `--action-cache-mb` clamps at startup to at most a quarter of this bound so new uploads keep headroom, [design 0006](design/0006-content-addressed-data-plane.md)) |
| `RUSTY_GRID_ACTION_CACHE_MB` | Master | Megabytes of cached output blobs held by the opt-in content-addressed action cache before LRU eviction (`--action-cache-mb`; default `512`, `0` disables caching; clamped at startup to at most a quarter of `--blob-store-mb` with a warning naming both flags, [design 0100](design/0100-action-cache.md)) |
| `RUSTY_GRID_MAPREDUCE_PARALLELISM` | Master | Maximum concurrent in-flight map/reduce chunk tasks (`--mapreduce-parallelism`; default `256`) |
| `RUSTY_GRID_MAX_CONNECTIONS` | Master | Maximum concurrent TCP connections allowed on grid port (`--max-connections`; default `1024`) |
| `RUSTY_GRID_MAX_PENDING_HANDSHAKES` | Master | Maximum connections permitted in pre-auth handshake state (`--max-pending-handshakes`; default `64`) |
| `RUSTY_GRID_AUTH` | Master | Peer admission mode (`--auth`, `[master].auth`: `secret`, `members`, or `both`; default `both`, [design 0051](design/0051-machine-identity-and-invites.md)) |
| `RUSTY_GRID_INSECURE` | Master, Worker, CLI & MCP | Allows the master to bind non-loopback or a worker, client, or `mcp` server to connect to a remote or auto-discovered master without a cluster secret (`--insecure`) |
| `RUSTY_GRID_DASHBOARD_PORT` | Master & `ox-mode` | HTTP listener port for embedded web dashboard on Master (`--dashboard-port`; default `8080`) and target dashboard port for `ox-mode dev status` (`--port`; for a dev cluster, drop `--port` and this variable so `dev status` reads the real port from `.dev_cluster.json`) |
| `OXIDE_SWARM_DASHBOARD_PORT` | Master | Alternative alias for dashboard HTTP port |
| `RUSTY_GRID_DASHBOARD_PORT_FILE` | Master | File path where bound dashboard HTTP port is written (`--dashboard-port-file`) |
| `OXIDE_SWARM_DASHBOARD_PORT_FILE` | Master | Alternative alias for dashboard port file |
| `RUSTY_GRID_DISABLE_WEB_UI` | Master | Disables embedding of Axum web dashboard server when set |
| `RUSTY_GRID_ENABLE_WEB_UI` | Master | Explicit override to force-enable web dashboard server (`1` or `true`) |
| `RUSTY_GRID_DISABLE_DISCOVERY` | Master | Disables UDP discovery beacon listener/broadcaster when set (wins over `--discovery-port`) |
| `RUSTY_GRID_DISCOVERY_PORT` | Master | UDP discovery beacon port (`--discovery-port`; default `8089`, `0` = off) |
| `OXIDESWARM_RENDEZVOUS` | Master, Worker, Clients & Agent Mesh | `http://HOST[:PORT][/PATH]` rendezvous registry URL for publishing or discovering the coordinator lease (`--rendezvous`; `https://` is rejected upfront) |
| `OXIDESWARM_RENDEZVOUS_LISTEN` | Rendezvous | Listen address for `oxideswarm rendezvous` (`--listen`; default `127.0.0.1:8090`) |
| `RUSTY_GRID_RENDEZVOUS` | Master, Worker, Clients & Agent Mesh | Secondary alias for `OXIDESWARM_RENDEZVOUS` |
| `OXIDE_DEV_MODE` | Master | Enables dashboard local development bypass on loopback interfaces (`1` or `true`; equivalent to `--dev`) |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | Master (`--features otel`) | Full `http://` or `https://` OTLP/HTTP JSON trace endpoint URL (`POST` as given; takes precedence over `OTEL_EXPORTER_OTLP_ENDPOINT`; URLs carrying embedded credentials are rejected, [design 0050](design/0050-scale-out-architecture.md)) |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Master (`--features otel`) | Base `http://` or `https://` OTLP collector URL (appends `/v1/traces` when path is empty or `/`; URLs carrying embedded credentials are rejected, [design 0050](design/0050-scale-out-architecture.md)) |
| `OTEL_SERVICE_NAME` | Master (`--features otel`) | `service.name` resource attribute exported on `oxideswarm::otel` task lifecycle spans (default `oxideswarm-master`, [design 0050](design/0050-scale-out-architecture.md)) |

#### Tier C: Worker Node Engine, GPU, CUDA, Blender & 3D Subsystem
| Variable | Component | Purpose |
| :--- | :--- | :--- |
| `OXIDESWARM_MASTER` | CLI & MCP | Target Master grid address (`--master HOST:PORT`, `auto`, or an iroh P2P connection ticket) |
| `RUSTY_GRID_MASTER_ADDR` | Worker & CLI | Target Master grid address (`--master HOST:PORT`, `auto`, or P2P ticket) |
| `RUSTY_GRID_MASTER` | Worker & CLI | Secondary alias for Master grid address |
| `RUSTY_GRID_P2P_TICKET` | Worker | Iroh P2P connection ticket for remote NAT traversal (`--p2p-ticket`) |
| `RUSTY_GRID_WORKER_NAME` | Worker & `worker` control | Advertised worker name (`--name`; persists UUID to `~/.oxideswarm/worker_id.<NAME>` and targets `<NAME>` for `oxideswarm worker pause\|resume\|status\|limits`) |
| `RUSTY_GRID_NAME` | Worker & `worker` control | Secondary alias for worker name (also used to target `oxideswarm worker pause\|resume\|status\|limits`) |
| `RUSTY_GRID_WORKER_TAGS` | Worker | Comma-separated user tags advertised to the master (`--tag`; matched by `submit --require-tag`) |
| `RUSTY_GRID_WORKER_ID_FILE` | Worker | Explicit file path where worker node UUID is persisted |
| `RUSTY_GRID_CORES` | Worker | Advertised CPU core count override (`--cores`) |
| `RUSTY_GRID_CPU_CORES` | Worker | Secondary alias for advertised CPU core count (`--cpu-cores`) |
| `RUSTY_GRID_RAM_MB` | Worker | Advertised RAM in megabytes override (`--ram-mb`) |
| `RUSTY_GRID_OVERRIDE_RAM_MB` | Worker | Secondary alias for advertised RAM override (`--override-ram-mb`) |
| `RUSTY_GRID_GPU` | Worker | Insist on real GPU activation (`--gpu`) |
| `RUSTY_GRID_ENABLE_GPU` | Worker | Secondary alias to request GPU activation |
| `RUSTY_GRID_NO_GPU` | Worker | Forcefully suppresses GPU discovery and advertising (`--no-gpu`) |
| `RUSTY_GRID_SIMULATE_GPU` | Worker | Advertises simulated GPU executing GEMM on CPU fallback (`--simulate-gpu`) |
| `RUSTY_GRID_GPU_NAME` | Worker | Custom advertised GPU model string (`--gpu-name`) |
| `RUSTY_GRID_VRAM_MB` | Worker | Override advertised GPU VRAM in megabytes (`--vram-mb`) |
| `RUSTY_GRID_GPU_VRAM_MB` | Worker | Secondary alias for advertised GPU VRAM override |
| `OXIDE_SWARM_VRAM_MB` | Worker | Fallback env alias read by capability detection for GPU VRAM in megabytes |
| `RUSTY_GRID_CUDA` | Worker | Explicitly advertise NVIDIA CUDA support (`--cuda`) |
| `RUSTY_GRID_ENABLE_CUDA` | Worker | Secondary alias to advertise CUDA support |
| `OXIDE_SWARM_CUDA` | Worker | Fallback env alias read by capability detection for CUDA support |
| `RUSTY_GRID_NO_CUDA` | Worker | Explicitly disable CUDA support (`--no-cuda`) |
| `RUSTY_GRID_DISABLE_CUDA` | Worker | Secondary alias to disable CUDA support |
| `OXIDE_SWARM_NO_CUDA` | Worker | Fallback env alias read by capability detection to disable CUDA support |
| `CUDA_PATH` / `CUDA_HOME` / `CUDA_ROOT` | Worker | Standard NVIDIA CUDA toolkit installation directories inspected during host capability probing |
| `RUSTY_GRID_BLENDER` | Worker | Explicitly advertise headless Blender capability (`--blender`) |
| `RUSTY_GRID_ENABLE_BLENDER` | Worker | Secondary alias to advertise Blender capability |
| `RUSTY_GRID_NO_BLENDER` | Worker | Explicitly disable headless Blender capability (`--no-blender`) |
| `RUSTY_GRID_DISABLE_BLENDER` | Worker | Secondary alias to disable Blender capability |
| `OXIDE_SWARM_NO_BLENDER` | Worker | Fallback env alias read by capability detection to disable Blender capability |
| `RUSTY_GRID_BLENDER_PATH` | Worker | Explicit path to the host Blender executable (`--blender-path`) |
| `OXIDE_SWARM_BLENDER_PATH` | Worker | Secondary alias for the host Blender executable path |
| `BLENDER_PATH` | Worker | Standard fallback environment variable for the host Blender executable path |
| `RUSTY_GRID_BLENDER_VERSION` | Worker | Override advertised Blender version string (`--blender-version`) |
| `OXIDESWARM_PYTHON` | Worker (3D) | Explicit Python 3 interpreter path for Tier 1 3D generation (`engines/generative_3d/entrypoint.py`) |
| `RUSTY_GRID_PYTHON` | Worker (3D) | Secondary alias for `OXIDESWARM_PYTHON` |
| `OXIDESWARM_GEN3D_SCRIPT` | Worker (3D) | Explicit path to `engines/generative_3d/entrypoint.py` when the worker runs outside the repository checkout |
| `RUSTY_GRID_ENABLE_PHYSICAL_GPU` | Worker | Force-enables hardware wgpu engine initialization when set to `1` |
| `RUSTY_GRID_REQUIRE_GPU` | Worker (Tests) | In tests (`1`), asserts that failure to initialize a physical GPU is fatal instead of skipping |
| `RUSTY_GRID_REQUIRE_BLENDER` | Worker (Tests) | In tests (`1` or `true`), asserts that a missing host Blender binary is fatal instead of skipping |
| `RUSTY_GRID_REQUIRE_SYMLINKS` | Worker / CLI (Tests) | In tests (`1`), asserts that Windows `ERROR_PRIVILEGE_NOT_HELD` (`1314`) on symbolic link creation is fatal instead of skipping |
| `RUSTY_GRID_REQUIRE_APPCONTAINER` | Worker (Tests) | In Windows isolation tests (set in CI), asserts that missing AppContainer preconditions are fatal instead of skipping |
| `RUSTY_GRID_REQUIRE_LANDLOCK` | Worker (Tests) | In Linux isolation tests (set in CI), asserts that missing Landlock preconditions are fatal instead of skipping |
| `RUSTY_GRID_REQUIRE_USERNS` | Worker (Tests) | In Linux isolation tests (set in CI), asserts that failing to enter an unprivileged user namespace is fatal instead of skipping |
| `RUSTY_GRID_REQUIRE_IPV6` | Worker (Tests) | In isolation tests, asserts that missing host outbound IPv6 connectivity is fatal instead of skipping |
| `RUSTY_GRID_MAX_CONCURRENCY` | Worker | Maximum simultaneous concurrent tasks executed (`--max-concurrency`) |
| `RUSTY_GRID_MAX_CONCURRENT_TASKS` | Worker | Secondary alias for maximum concurrent tasks (`--max-concurrent-tasks`) |
| `RUSTY_GRID_SANDBOX_BASE_DIR` | Worker | Base filesystem directory for task execution sandboxes (`--sandbox-base-dir` outranks it; used as given on Unix, checked and created with a protected owner-only DACL on Windows). Without either, the worker uses `<TMPDIR or temp dir>/rusty_grid-<euid>/sandboxes` on Unix, private to its user ([design 0021](design/0021-private-default-sandbox-base.md)), and `%TEMP%\rusty_grid\sandboxes` on Windows |
| `RUSTY_GRID_ISOLATION` | Worker | Isolation level of task processes (`--isolation`): `off`, `fs`, or `fs+net` |
| `RUSTY_GRID_ISOLATION_READ_DIRS` | Worker | OS path-list-separated (`:` on Unix, `;` on Windows) external read-only runtime directories permitted under `--isolation fs` or `fs+net` (`--isolation-read-dir`, `[worker].isolation_read_dirs`, [design 0074](design/0074-external-runtime-allowlist-and-gpu-workloads.md)) |
| `RUSTY_GRID_ACL_GRANT_LOG` | Worker | Explicit path to the reversible Windows AppContainer ACL grant manifest file (default: `<OXIDESWARM_HOME>/windows_acl_grants.txt`, else `~/.oxideswarm/windows_acl_grants.txt`) |
| `RUSTY_GRID_ISOLATION_NO_USERNS` | Worker | When set on Linux, forces `fs+net` isolation to skip unprivileged user namespaces and rely on seccomp `socket()` refusal ([design 0033](design/0033-os-level-task-isolation.md)) |
| `RUSTY_GRID_TASK_PRIORITY` | Worker | Process scheduling priority (`--task-priority`): `normal`, `below-normal`, or `idle` |
| `RUSTY_GRID_KEEP_SANDBOXES` | Worker | Retains task working directories upon completion (`--keep-sandboxes`) |
| `RUSTY_GRID_BLOB_CACHE_MB` | Worker | Megabytes of task input and output files cached in `<sandbox base>/cache/blobs` (`--blob-cache-mb`; default `2048`) |
| `RUSTY_GRID_OUTPUT_LIMIT_MB` | Worker | Megabytes of output files one task may bring back; more fails the task (`--output-limit-mb`; default `1024`) |
| `RUSTY_GRID_WORKSPACES` | Worker | Enables persistent named workspaces on the worker (`--workspaces`, `[worker].workspaces`; default `false`, [design 0039](design/0039-agent-workspaces.md)) |
| `RUSTY_GRID_WORKSPACE_ROOT` | Worker | Root directory of the persistent workspace store (`--workspace-root`, `[worker].workspace_root`; default `<cache dir>/oxideswarm/workspaces`) |
| `RUSTY_GRID_WORKSPACE_LIMIT_MB` | Worker | Per-workspace disk quota in MiB (`--workspace-limit-mb`, `[worker].workspace_limit_mb`; default `20480`) |
| `RUSTY_GRID_MAX_WORKSPACES` | Worker | Maximum persistent workspaces retained on disk before idle LRU eviction (`--max-workspaces`, `[worker].max_workspaces`; default `8`) |
| `RUSTY_GRID_STANDBY_MASTER` / `OXIDESWARM_STANDBY_MASTER` | Worker | Opt-in standby master handover target (`--standby-master`, `[worker].standby_master`; default `false`, protocol 13, design 0131 D6). Detached takeovers and reboot-recovered masters log to `$OXIDESWARM_HOME/run/master.log` (private permissions) |
| `RUSTY_GRID_STANDBY_LISTEN` / `OXIDESWARM_STANDBY_LISTEN` | Worker | Grid listen address used when a `--standby-master` worker takes over (`--standby-listen`, `[worker].standby_master_listen`) |
| `RUSTY_GRID_WORKSPACE_MAX_FILES` | Verify Gate | Maximum file count scanned when `oxideswarm verify` syncs a worktree (`--workspace-max-files`; default `100000`, [design 0111](design/0111-team-plan-leases-and-verify-gate.md)) |
| `RUSTY_GRID_WORKSPACE_MAX_MB` | Verify Gate | Maximum total MiB scanned when `oxideswarm verify` syncs a worktree (`--workspace-max-mb`, falls back to `[worker].workspace_limit_mb`; default `2048`, [design 0111](design/0111-team-plan-leases-and-verify-gate.md)) |
| `OXIDESWARM_MAX_VERIFIES_PER_HOUR` | Verify Gate | Rolling-hour verify run cap per agent enforced by `oxideswarm verify` and MCP `verify` (`--max-verifies-per-hour`; default `20`, [design 0111](design/0111-team-plan-leases-and-verify-gate.md)) |
| `RUSTY_GRID_NO_PORTAL` | Worker | Leaves out the standby portal on `:8080` (`--no-portal`), e.g. for a second worker on one machine |
| `RUSTY_GRID_NO_BATTERY` | Worker | Disables host battery and thermal probing in `oxideswarm worker` (`1`, `true`, `yes`, or `on`), logging a startup warning; `--no-tasks-on-battery` is ignored with a warning while this is set ([design 0028](design/0028-host-battery-probe-override.md)) |
| `RUSTY_GRID_SESSION_RESUME_GRACE_SECS` | Worker | Optional upper bound in seconds on how long the worker keeps running tasks alive across a disconnect (`--session-resume-grace-secs`, `[worker].session_resume_grace_secs`; clamped to `hold - dead_peer_timeout - 3 s`, `0` disables worker session resume, [design 0046](design/0046-master-durability.md)) |
| `RUSTY_GRID_CONTROL_SOCKET` | Worker & `worker` control | Explicit local Unix socket path or Windows named pipe for `oxideswarm worker` and `oxideswarm worker pause\|resume\|status\|limits` (`--control-socket`, [design 0113](design/0113-contributor-controls.md)) |
| `OXIDESWARM_CONTROL_SOCKET` | Worker & `worker` control | Secondary alias for `RUSTY_GRID_CONTROL_SOCKET` |
| `RUSTY_GRID_NO_GPU_TASKS` | Worker | Refuse GPU task assignments (`Task rejected by worker: no gpu tasks`) while continuing to run CPU tasks (`--no-gpu-tasks`, `[worker].no_gpu_tasks`, [design 0113](design/0113-contributor-controls.md)) |
| `RUSTY_GRID_LOCAL_MAX_CPU_PCT` | Worker | Hold new tasks while 30 s average host CPU % (excluding the worker's task trees) exceeds `1..=100` (`--local-max-cpu-pct`, `[worker].local_max_cpu_pct`, [design 0113](design/0113-contributor-controls.md)) |
| `RUSTY_GRID_HOURS` | Worker | Allowed local wall-clock weekly schedule (`--hours`, `[worker].hours`, [design 0113](design/0113-contributor-controls.md)) |
| `RUSTY_GRID_MAX_TASK_HOURS_PER_DAY` | Worker | Maximum cumulative task run time per local calendar day in `(0, 24]` hours (`--max-task-hours-per-day`, `[worker].max_task_hours_per_day`, [design 0113](design/0113-contributor-controls.md)) |
| `RUSTY_GRID_NO_TASKS_ON_BATTERY` | Worker | Hold new tasks while operating on battery power (`--no-tasks-on-battery`, `[worker].no_tasks_on_battery`, [design 0113](design/0113-contributor-controls.md)) |
| `RUSTY_GRID_NO_TASKS_ON_METERED` | Worker | Hold new tasks while on a metered network (`--no-tasks-on-metered`, `[worker].no_tasks_on_metered`, [design 0113](design/0113-contributor-controls.md)) |
| `RUSTY_GRID_HOLD_ENDS_TASKS` | Worker | Also hand back already-running tasks when battery, metered, hours, or daily cap triggers a hold (`--hold-ends-tasks`, `[worker].hold_ends_tasks`, [design 0113](design/0113-contributor-controls.md)) |
| `RUSTY_GRID_KEEP_AWAKE` | Worker | Enable (`1`/`true`, default) or disable (`0`/`false`) unprivileged idle-sleep assertion while running tasks on mains power (`--keep-awake` / `--no-keep-awake`, `[worker].keep_awake`, `PWR-4`, [design 0121](design/0121-worker-sleep-resilience.md)) |

#### Tier D: Task Child Process Injection Environment
| Variable | Component | Purpose |
| :--- | :--- | :--- |
| `RUSTY_GRID_TASK_ID` | Task Runner | UUIDv4 string of the currently executing task (injected into child env) |
| `RUSTY_GRID_RUN_TOKEN` | Task Runner | Per-run UUIDv4 token injected into task child processes for descendant process-tree attribution, cleanup (`setsid()` survivors), and `NET-9b` worker-owned CPU attribution |
| `RUSTY_GRID_WORKER_ID` | Task Runner | UUIDv4 string of the assigned worker node |
| `RUSTY_GRID_SANDBOX_DIR` | Task Runner | Absolute path to the isolated scratch working directory (or the workspace `tree/` directory for workspace tasks) |
| `RUSTY_GRID_WORKSPACE` | Task Runner | Workspace name when the task runs inside a persistent named workspace (`Task::workspace`) |
| `RUSTY_GRID_WORKSPACE_DIR` | Task Runner | Absolute path to `<workspace_root>/<name>/tree` when the task runs inside a persistent named workspace |
| `OXIDESWARM_CHECKPOINT_DIR` | Task Runner | Absolute path to the sandbox-private checkpoint directory for `Command`, `ShellScript`, and `Workspace` tasks (excluded from `--output` globs; at most 4,096 entries, 32 levels deep, 12 MiB encoded; large checkpoints are accepted at most every 5 s; not captured on Windows under `--isolation`; [design 0102](design/0102-process-task-checkpoints.md)) |
| `OX_SHARD_INDEX` | `oxideswarm shard` / MCP `shard` | 1-based shard index (`1..=OX_SHARD_TOTAL`) injected into each shard's `TaskSpec::Command` or `TaskSpec::ShellScript` environment (overrides colliding `--env` entries) |
| `OX_SHARD_TOTAL` | `oxideswarm shard` / MCP `shard` | Total shard count (`N`) injected into each shard's environment (overrides colliding `--env` entries) |
| `OXIDESWARM_BUILD_ONCE_ARCHIVE` | `oxideswarm shard --build-once` | Sandbox-relative path to the staged `(os, arch)` `cargo nextest archive` file inside shard `Task::inputs` (overrides colliding `--env` entries) |
| `OXIDESWARM_MATRIX_CELL` | `oxideswarm submit --matrix` / MCP `submit` | Label of the matrix cell injected into each cell's `TaskSpec::Command` or `TaskSpec::ShellScript` environment ([design 0101](design/0101-matrix-fanout.md)) |
| `OXIDESWARM_MATRIX_INDEX` | `oxideswarm submit --matrix` / MCP `submit` | 0-based index of the matrix cell injected into each cell's `TaskSpec::Command` or `TaskSpec::ShellScript` environment ([design 0101](design/0101-matrix-fanout.md)) |

#### Tier E: Subnet Discovery & Network Helpers
| Variable | Component | Purpose |
| :--- | :--- | :--- |
| `OXIDESWARM_DISCOVERY_CANDIDATES` | Discovery | Comma-separated list of candidate IP addresses (`IP` or `IP:PORT`) probed during Tier 2 unicast discovery |
| `RUSTY_GRID_DISCOVERY_CANDIDATES` | Discovery | Secondary alias for `OXIDESWARM_DISCOVERY_CANDIDATES` |
| `OXIDESWARM_RENDEZVOUS` | Discovery | Tier 3 HTTP rendezvous registry URL for discovery fallback on isolated subnets |
| `RUSTY_GRID_RENDEZVOUS` | Discovery | Secondary alias for `OXIDESWARM_RENDEZVOUS` |
| `RUSTY_GRID_PAIR_BIND_HOST` | Pairing (Tests) | Internal test override for the TCP/UDP bind host used by `oxideswarm invite --code` / `join --code` (e.g. `127.0.0.1`; [design 0052](design/0052-short-code-pairing.md)) |
| `RUSTY_GRID_PAIR_UDP_PORT` | Pairing (Tests) | Internal test override for the short-code pairing UDP discovery port (`0` selects an ephemeral port; [design 0052](design/0052-short-code-pairing.md)) |
| `RUSTY_GRID_HANDOVER_BIND_HOST` | Handover (Tests) | Internal test override for the TCP/UDP bind host used by `oxideswarm handover give` / `take` (e.g. `127.0.0.1`; design 0127) |
| `RUSTY_GRID_HANDOVER_UDP_PORT` | Handover (Tests) | Internal test override for the handover short-code UDP discovery port (`0` selects an ephemeral port; design 0127) |
| `RUSTY_GRID_TEST_ALLOW_STANDBY_IN_JOB` | Handover (Tests) | Internal Windows test override allowing `--standby-master` inside `cargo test`'s `KILL_ON_JOB_CLOSE` runner job (never set in production or by `oxideswarm-tray`) |

#### Tier F: Agent Mesh Framework
| Variable | Component | Purpose |
| :--- | :--- | :--- |
| `OXIDE_MESH_TOKEN` | Agent Mesh | Shared token authenticating `agent-mesh` nodes and HTTP API callers against `agent-mesh hub` (`--token`; stripped from child task environments) |
| `OXIDE_MESH_TLS_CA` | Agent Mesh | Path to an additional trusted CA certificate (PEM or DER) for `wss://` hub connections behind a private TLS proxy (`--tls-ca`; proxy leaf certificate must have `CA:FALSE` and `subjectAltName`, signed by a `CA:TRUE` root) |
| `OXIDE_MESH_NO_SHELL` | Agent Mesh / Launchers | When set to `1`, disables `shell_exec` command execution on node launchers (`--no-shell`; PowerShell launcher: `-NoShell`) |
| `OXIDE_GRID_MASTER` | Agent Mesh | Bind address for the embedded Grid Master inside `agent-mesh hub` (`--grid-master`) |
| `OXIDE_GRID_CONNECT` | Agent Mesh | Target already-running Master address (`HOST:PORT`, bare `HOST`, `auto`, or iroh P2P ticket) for `agent-mesh hub --grid-connect` (conflicts with `OXIDE_GRID_MASTER`; [design 0104](design/0104-mesh3-remote-master-bridge.md)) |

#### Tier G: Platform Packaging, Service Automation, Agent Hub & Launchers
| Variable | Component | Purpose |
| :--- | :--- | :--- |
| `OXIDESWARM_HOME` | Global & Launchers | Custom state directory override (default: `~/.oxideswarm` / `%USERPROFILE%\.oxideswarm`) |
| `OXIDESWARM_BIN` | Launchers | Explicit binary path override for shell and PowerShell launchers |
| `OXIDESWARM_CLUSTER_PORT` | Launchers | TCP port override used by `switch_role.sh` / `windows\oxctl.ps1` (default: `8088`) |
| `OXIDESWARM_DASHBOARD_PORT` | Launchers | Dashboard port override used by `switch_role.sh` / `windows\oxctl.ps1` (default: `8080`) |
| `OXIDESWARM_WORKER_NAME` | Launchers | Worker node name assigned by launcher automation scripts |
| `OXIDESWARM_CARGO_FEATURES` | Launchers | Cargo features used during automated on-demand compilation (default: `gpu-wgpu`) |
| `OXIDESWARM_P2P_TICKET` | Windows Service | Ticket storage variable used by Windows PowerShell service wrappers |
| `OXIDESWARM_CONFIG` | Windows Service | Machine-level config path read by `packaging/windows/ServiceWrapper.cs` |
| `OXIDESWARM_LOG_DIR` | Windows Service | Machine-level log directory read by `packaging/windows/ServiceWrapper.cs` |
| `OXIDESWARM_AGENT_HUB` | Agent Bridge | Google Drive / shared folder path for `scripts/agent_bridge.py` |
| `OXIDESWARM_AGENT_ID` | Agent Bridge | Identity of `scripts/agent_bridge.py` when `--agent-id` is not given (default: the platform, `mac`, `win` or `linux`); a machine sets it in `.claude/settings.local.json` to give the shared Claude Code hooks its own mailbox ([design 0007](design/0007-agent-bridge-message-trigger.md) D5) |
| `OXIDESWARM_EVENT_KIND` / `OXIDESWARM_EVENT_FILE` / `OXIDESWARM_EVENT_TITLE` / `OXIDESWARM_EVENT_PRIORITY` / `OXIDESWARM_EVENT_FROM` | Agent Bridge | Event metadata variables passed to `--on-event` hooks by `scripts/agent_bridge.py watch` |
| `OXIDESWARM_SYNC_DIR` | Sync Probe | Base directory override for `scripts/sync_network/sync_network.py` |
| `OXIDE_ROOT` | Benchmarks | Root workspace directory override used by benchmark runners |
| `OXIDESWARM_DOWNLOAD_BASE` | Install Scripts | Download base URL override for `scripts/install.sh` and `scripts/install.ps1` (default: `https://github.com/DuongNAD/OxideSwarm/releases/download`; [design 0059](design/0059-first-users.md)) |
| `OXIDESWARM_USB_DOWNLOAD_BASE_URL` | USB Setup Kit (Tests) | Internal test override for the HTTPS release download base URL used by `oxideswarm usb create --download` (default: `https://github.com/DuongNAD/OxideSwarm/releases/download`; [design 0053](design/0053-usb-setup-kit.md)) |
| `OXIDESWARM_USB_ONLINE_SUMS_URL` | USB Setup Kit (Tests) | Internal test override for the HTTPS `SHA256SUMS` verification URL used by `oxideswarm usb create` (`off` disables online verification; [design 0053](design/0053-usb-setup-kit.md)) |
| `OXIDESWARM_UPDATE_BASE_URL` | Remote Update (`oxideswarm update`) | Override the GitHub Releases API base URL (default: `https://api.github.com/repos/DuongNAD/OxideSwarm`) for a private HTTPS mirror or loopback test server (`http://` permitted strictly on loopback `127.0.0.1`, `[::1]`, or `localhost`; [design 0118](design/0118-remote-update.md)) |
| `OXIDESWARM_UPDATE_TEST_PUBKEY` | Remote Update (Tests) | Ephemeral 32-byte ed25519 verifying key (64-char hex or base64) accepted **only** when `OXIDESWARM_UPDATE_BASE_URL` targets loopback; refused with exit `21` for any non-loopback base URL ([design 0118](design/0118-remote-update.md)) |
| `OXIDESWARM_TOOLS_LOCK` | USB Setup Kit | Override path to the SHA-256-pinned developer toolset lock file read by `packaging/usb/make_kit.sh --toolset` (default: `packaging/usb/tools.lock`; [design 0110](design/0110-tools-on-kit-machines.md)) |
| `OXIDESWARM_TOOLS_CACHE` | USB Setup Kit | Local download cache directory for `packaging/usb/make_kit.sh --toolset` when `--tools-dir` is unset (default: `${XDG_CACHE_HOME:-$HOME/.cache}/oxideswarm/usb-tools`; [design 0110](design/0110-tools-on-kit-machines.md)) |
| `OXIDESWARM_TOOLS_NOTICE_FILE` | USB Setup Kit | Explicit notice file copied into `<KIT>/tools/NOTICE.txt` by `packaging/usb/make_kit.sh --toolset` instead of generating default licence notices ([design 0110](design/0110-tools-on-kit-machines.md)) |
| `OX_SCRIPT_ROOT` | Test Suite | Custom script root used by `test_launcher_scripts.py` for regression verification |

### Workflow modes (`ox-mode`)

`ox-mode` runs the project's own test, development, documentation and research workflows:

```bash
# Launch the interactive terminal UI (TUI) menu:
./ox-mode

# Code Quality & Testing Mode (Linting + Flaky test detection):
./ox-mode test lint     # clippy + rustfmt + the source file size check
./ox-mode test size     # only the size check: a Rust file's production part may not exceed 3,000 lines (design 0080)
./ox-mode test flaky --iterations 5

# Development Mode (Live-reload file watcher and local dev cluster):
./ox-mode dev watch
./ox-mode dev cluster   # binds OS-picked loopback ports (127.0.0.1:0), prints the dashboard URL, and records them in .dev_cluster.json
./ox-mode dev status    # probes the dashboard port from .dev_cluster.json (drop --port / RUSTY_GRID_DASHBOARD_PORT for a dev cluster)
./ox-mode dev stop

# Research & Performance Profiling Mode:
./ox-mode research bench
./ox-mode research distributed
```

A local dev cluster no longer binds the dashboard on `8080`: `./ox-mode dev cluster` prints the dashboard URL and writes the real port to `.dev_cluster.json`, so drop `--port` and `RUSTY_GRID_DASHBOARD_PORT` when running `./ox-mode dev status` against a dev cluster.

## Development

The architecture map is [CLAUDE.md](../CLAUDE.md); the documentation index and the writing standard are [docs/README.md](README.md). A change to behaviour, a CLI flag, an environment variable or the wire format comes with a design record in [docs/design/](design/) and an update of the reference tables in this file, in the same pull request. OpenSSF Scorecard results: [scorecard.dev](https://scorecard.dev/viewer/?uri=github.com/DuongNAD/OxideSwarm).

### Repository layout

```text
OxideSwarm/
├── Cargo.toml                     # Workspace root manifest (no root package)
├── README.md                      # Overview, install, quick start
├── CLAUDE.md                      # Architecture map for AI coding assistants
├── docs/                          # README.md (index + writing standard), reference.md (this file), SECURITY.md (threat model),
│                                  # guides/ (runbooks), design/ (design records)
├── DEPLOYMENT.md                  # Agent Mesh deployment guide
├── ANDROID_ARCHITECTURE.md        # Android architecture (parts are design only, marked as such)
├── switch_role.sh                 # Master <-> Worker role switcher for macOS / Linux
├── connect_remote.sh              # P2P WAN pairing for macOS / Linux
├── connect_remote.cmd             # P2P WAN pairing for Windows
├── test_integration.sh            # E2E: 1 master + 3 workers on loopback, private HOME
├── run_chaos_test.sh              # local failover test (kills a worker that holds running tasks)
├── run_cluster_benchmark.sh       # two-node benchmark (two local workers, or a phone via adb)
├── ox-mode -> scripts/mode.sh     # Unified CLI & TUI workflow automation runner
├── windows/                       # Windows launchers (oxctl.ps1 engine + .cmd/.vbs wrappers)
├── assets/                        # Vector branding assets
├── benchmarks/interconnect/       # Interconnect comparison: static recorded data + a validator script
├── engines/
│   ├── generative_3d/             # Tier-1 3D generation Python entrypoint (`entrypoint.py`)
│   └── autorig/                   # Headless Blender 4.5 LTS auto-rigging driver (`blender_rig.py`)
├── scripts/
│   ├── sync_network/              # Shared-folder reachability probe (not part of the grid)
│   ├── agent_bridge.py            # Multi-agent hub bridge (heartbeat, mailbox, activity, claims)
│   ├── agent_node.py              # Lightweight Python agent node client
│   ├── ci_changes.py              # Docs-only PR path classifier for CI-2 (design 0116)
│   ├── install.sh / install.ps1   # User-local release installers for macOS/Linux and Windows
│   └── mode.sh                    # Workflow mode automation script
├── packaging/
│   ├── agent_mesh/                # Agent node launchers (windows / macos / ubuntu / android)
│   ├── windows/                   # Windows service: ServiceWrapper.cs (csc.exe) or WinSW, installer, verifier
│   ├── android/                   # Android app project, Termux worker daemon, JNI build script
│   ├── macos/                     # LaunchDaemon installer / verifier / uninstaller
│   └── usb/                       # USB setup kit builder (make_kit.sh, tools.lock) and kit installers
├── crates/
│   ├── core/                      # [Layer 1] Wire protocol, codec, cluster_auth (secret handshake), discovery, workflow modes
│   ├── master/                    # [Layer 1] Scheduler, GPU routing, FSM, LRU bounding, Axum dashboard, RBAC auth
│   ├── worker/                    # [Layer 1] Task runner, process-tree kill, CPU SIMD / wgpu compute, gen3d, autorig, standby portal
│   ├── cli/                       # [Layer 1] `oxideswarm` / `rusty-grid` / `ox-mode`; connect.rs (client plumbing), secret_cmd.rs
│   ├── tray/                      # [Layer 1] `oxideswarm-tray` contributor tray app supervising a local worker (`TRAY-1`, `TRAY-4`)
│   ├── android_bridge/            # [Layer 2] JNI bridge (liboxideworker.so)
│   └── agent_mesh/                # [Layer 3] Axum WebSocket relay hub & agent client
└── tests/                         # Integration tests (registered per crate in Cargo.toml) and Python suites
```

### Generative 3D and auto-rigging (`3d` feature)

These task types build only with the Cargo feature `3d` (`cargo build --release --bin oxideswarm --features 3d`). A worker built without it does not advertise them, and the master never places a 3D task on it. The code is in `crates/worker/src/gen3d`, `crates/worker/src/autorig` and `engines/`.

The worker executes two 3D asset pipeline task types (architecture and limits in [docs/design/0023-generative-3d-and-autorig-subsystem.md](design/0023-generative-3d-and-autorig-subsystem.md), [0015](design/0015-engine-names-and-cpu-fallback.md), [0017](design/0017-honest-3d-sdf-fallback.md), [0105](design/0105-3d2-vram-blender-routing.md), and [0106](design/0106-3d3-honest-autorig-options.md)):

| Subsystem | Task Spec & CLI | Execution Tiers & Drivers | Current Limits (`docs/BACKLOG.md`) |
| :--- | :--- | :--- | :--- |
| **Generative 3D** (`crates/worker/src/gen3d`) | `TaskSpec::Generative3D(Generative3DSpec)` via `oxideswarm submit --type 3d --prompt <TEXT> [--quality fast\|standard\|high] [--engine auto\|sdf\|triposr] [-o <OUT.glb>]` | **Tier 0 (`sdf`, `auto`)**: in-process pure-Rust analytical SDF Marching Cubes (`32³`/`48³`/`64³`), manifold topology repair, conformal box UV unwrapping, barycentric PBR albedo PNG baking, and binary glTF 2.0 (`.glb`) export on CPU (`device_name = "Procedural-SDF-PureRust"`, no GPU required), with task `timeout` and cooperative `AtomicBool` cancellation settling within `<= 1 s`.<br>**Tier 1 (`triposr` stub, `3D-1`)**: supervised Python subprocess running `engines/generative_3d/entrypoint.py` (located via `OXIDESWARM_GEN3D_SCRIPT` or relative to the worker working directory, using `OXIDESWARM_PYTHON` / `RUSTY_GRID_PYTHON` / `.venv`). | **Implemented (`3D-2`, `3D-3`); Partial (`3D-1`)**: Tier 0 maps prompt keywords (`robot`/`mech`/`droid`/`cyber`/`armor`, `chibi`/`cute`/`mascot`/`creature`/`stylized`, `orb`/`sphere`/`math`/`test`, else humanoid) to four fixed analytical SDF presets (`SdfPreset`) and rejects `--image` input. `engines/generative_3d/entrypoint.py` is a stub with no model code that exits `1` unconditionally (`Planned` under `3D-1`); `--engine trellis` is refused upfront. Scheduler VRAM routing (`3D-2`, [design 0105](design/0105-3d2-vram-blender-routing.md)) enforces explicit `--vram-mb <MB>` and applies preset defaults (`fast` = `2048` MB, `standard` = `4096` MB, `high` = `6144` MB) for non-`sdf` tasks when `--gpu` is set or `--quality high` is requested (preserving `0` MB CPU defaults for `sdf` and non-GPU `fast`/`standard` `auto`/`triposr` tasks), with non-blocking CLI `ListWorkers` preflight warnings on `stderr`. |
| **Auto-Rigging & Animation** (`crates/worker/src/autorig`) | `TaskSpec::AutoRig(AutoRigSpec)` via `oxideswarm submit --type autorig --input-mesh <MESH.glb\|.gltf\|.obj> [--rig-preset biped\|quadruped\|generic] [--embed-animations idle,walk,turnaround] [--preferred-provider builtin\|auto\|blender] [-o <OUT.glb>]` | **Built-in (`builtin`)**: in-process pure-Rust `.glb`/`.obj` loader (with UTF-8 BOM/whitespace stripping; refuses `.gltf`), 3×3 PCA symmetry and anatomical landmark extraction (including longitudinal `QuadrupedLandmarks`), preset-specific topological DAG armatures (`biped` 15 joints, `quadruped` 19 joints, `generic` 5 axial joints) + 4×4 Inverse Bind Matrices, geodesic surface skinning with sagittal barrier and top-4 weight normalization, procedural TRS keyframe synthesis (`idle` 73 frames, `walk` 37 frames, `turnaround` 97 frames at 30 Hz), and rigged `.glb` export (`device_name = "OxideSwarm-AutoRig-Builtin"`, stdout `provider: builtin`).<br>**Headless Blender (`blender`)**: supervised Blender subprocess (`--blender-path` / `RUSTY_GRID_BLENDER_PATH`, sharing `rusty_grid_core::capabilities::resolve_blender_binary`) running `engines/autorig/blender_rig.py` (on-disk or embedded via `include_str!`) with `--python-exit-code 1`, `--preset`, magic-byte `.glb`/`.gltf`/`.obj` staging (leading BOM/whitespace stripped on `.obj`/`.gltf`), and 97-frame `turnaround` keyframes (`device_name = "OxideSwarm-AutoRig-Blender"`, stdout `provider: blender`). | **Implemented (`3D-2`, `3D-3`)**: `TaskSpec::validate()` and worker/Blender drivers refuse empty or unknown `rig_preset`, `embed_animations`, and `preferred_provider` values upfront. `--preferred-provider blender` sets `requires_blender` on `TaskView`/`Shape` so the master scheduler and straggler reaper route exclusively to `has_blender == true` workers (with CLI preflight `stderr` warning when none are connected), and fails explicitly if Blender is missing or exits non-zero; `auto` falls back to `builtin` only on missing Blender or non-cancel/non-timeout errors, while omitted/`None` uses `builtin`. Both Blender process-tree supervision and cooperative `AtomicBool` Rust rigging honor task `timeout` and `cancel_rx`, settling within `<= 1 s`. |

### Tests and verification

`cargo test --workspace` runs the unit, integration and stress tests of every crate, and CI runs it on Linux, macOS and Windows for code pull requests and pushes to `master` (documentation-only pull requests run the Ubuntu matrix only via `scripts/ci_changes.py`, gated by `ci required`; `CI-2`, [design 0116](design/0116-cut-macos-ci-load.md)). Tests that need the public iroh relays are `#[ignore]` by default and run weekly in the CI job `p2p-wan-relay`. Targets that need the `3d` or `gpu-wgpu` features run in their own CI jobs.

```bash
# Rust unit and integration tests (slow: many stress tests)
cargo test --workspace

# Agent Mesh against the RUST hub (build first with: cargo build -p agent_mesh)
cargo test -p agent_mesh
python3 tests/test_agent_mesh_token_auth.py
python3 tests/test_agent_mesh_rust_hub_cross_interop.py

# Protocol simulation against a PYTHON reference hub (tests/run_mesh_simulation_tests.py does NOT start the Rust hub)
python3 tests/run_mesh_simulation_tests.py

# Launcher / installer scripts (switch_role.sh, connect_remote.sh, Termux supervisor, macOS installer dry-run,
# line endings, no hard-coded owner values): runs them against fake binaries in a private HOME; no build needed
python3 tests/test_launcher_scripts.py

# End-to-end on loopback: 1 master + 3 workers, one simulated-GPU worker. Uses a private HOME and
# ephemeral ports, touches no running master/worker and only signals the PIDs it started.
./test_integration.sh

# Failover: starts its own cluster, SIGKILLs a worker that holds running tasks, checks re-execution
./run_chaos_test.sh

# Throughput of two nodes (two local worker processes by default; --adb-id SERIAL uses a phone)
./run_cluster_benchmark.sh

# Static comparison data check + two local Rust benches (does NOT measure Tailscale or Cloudflare)
./benchmarks/interconnect/run_comparative_benchmark.sh
```

The scripts exit non-zero and say FAIL when a check fails; their reports are computed from what was observed in
that run.

**Benchmarks.** [benchmarks/grid](../benchmarks/grid/README.md) measures no-op task overhead with 1 to 4 workers, a first versus a repeated upload of the same input tree, and `AX-2` Spike R2 / Measure M1 sharded runs on loopback, with the script that produced each dated record in [benchmarks/grid/results](../benchmarks/grid/results). The records state their machine, load and limits.
