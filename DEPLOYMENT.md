# OxideSwarm Agent Mesh: Cross-Platform Deployment & Operations Guide

The **OxideSwarm Agent Mesh** is a communication layer enabling coding agents and developer automation nodes to connect, exchange telemetry, transmit data payloads, and route structured commands across **Windows, macOS, Ubuntu Linux, and Android** over a local network (LAN) or a tunnel you control.

> **Security first.** Every node of the mesh executes what the hub forwards to it, including `shell_exec` and
> arbitrary programs, with the rights of the account the node runs under. The hub therefore:
> * listens on `127.0.0.1:8088` by default; a non-loopback `--listen` needs `--token` (or `OXIDE_MESH_TOKEN`),
>   or the explicit `--insecure` flag, which lets anyone who reaches the port run commands on every node;
> * does **not** encrypt on its own listener: `ws://` sends the token and every command in clear text. Use `wss://`
>   behind a TLS-terminating proxy (pass `--tls-ca <PEM/DER>` / `OXIDE_MESH_TLS_CA` when the proxy uses a private CA;
>   the proxy certificate must be a `CA:FALSE` leaf with `subjectAltName` signed by a `CA:TRUE` root, because `rustls`
>   refuses a single self-signed `openssl req -x509` `CA:TRUE` certificate with `CaUsedAsEndEntity`),
>   or a VPN / SSH tunnel;
> * must **never be published to the Internet** (no quick tunnels, no router port forward).
>
> This mesh is separate from the compute grid (master/workers, `README.md`), which has its own cluster secret and encrypts post-handshake TCP traffic via ChaCha20-Poly1305 (`0x04`).
> Both default to TCP port 8088: when they run on one machine give the hub another port (examples below use 8090).
> Full model: [docs/SECURITY.md](docs/SECURITY.md).

---

## 1. Architectural Overview

```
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

### Key Technical Pillars:
1. **100% NAT & Firewall Traversal (Outbound WebSocket Transport):**
   Nodes initiate persistent outbound TCP/WebSocket connections (`ws://` or `wss://`). Nodes never open inbound listening ports; only the Hub host has to be reachable (same LAN, VPN or SSH tunnel). That lets a node behind NAT or CGNAT take part, as long as it can reach the Hub.
2. **Targeted Node-to-Node Routing:**
   Nodes register with unique canonical IDs (e.g. `node-windows-case`, `node-android-s24`). Commands are routed point-to-point via the Hub without broadcast storming. The Hub rejects a second node that claims an id already in use and checks that the `from` of every envelope is the registered node.
3. **Dual Client Runtime:**
   - **Native Rust Binary (`agent-mesh`):** a single executable.
   - **Python Client (`scripts/agent_node.py`):** no compilation, needs Python 3.8+ and `websockets`; runs on Termux, servers, and desktops.
4. **Delivery tracking and payload integrity:**
   TCP stream ordering paired with application-layer **Correlation IDs (UUIDv4)**, two-tier delivery acknowledgments (`DeliveryAck`, `DeliveryNack`), and **SHA-256 verification of data payloads** (a check against corruption, not authentication).

---

## 2. Quickstart: Launching the Hub

The **OxideRelay Hub** serves as the central message switchboard and active directory catalog.

### Option A: Using the Rust Binary (`agent-mesh`)
```bash
# Build the binary
cargo build --release -p agent_mesh

# Choose a hub token (any strong random string); the hub and every node / client need the same one
export OXIDE_MESH_TOKEN="$(openssl rand -hex 24)"

# Loopback only (this machine); the token is optional here
./target/release/agent-mesh hub --listen 127.0.0.1:8090

# Reachable from other machines on a LAN you trust: a token is mandatory (--insecure is the unsafe override)
./target/release/agent-mesh hub --listen 0.0.0.0:8090
```
`--token` exists on every subcommand but is visible in the process list; prefer the `OXIDE_MESH_TOKEN` environment variable.

### Option B: On Windows
```powershell
$env:OXIDE_MESH_TOKEN = "<your hub token>"
.\target\release\agent-mesh.exe hub --listen 0.0.0.0:8090
```

### Hub HTTP endpoints:
The Hub also answers plain HTTP on the same port. When a token is configured, `/api/nodes` and `/api/status` need `Authorization: Bearer <token>`; the health check is open. Without a token they only answer requests whose `Host` is a loopback name (`127.0.0.1`, `localhost`, `[::1]`), so a web page cannot read them through DNS rebinding; to read them from another machine, start the hub with a token.
- **Node Catalog:** `http://127.0.0.1:8090/api/nodes` (connected nodes and capabilities)
- **Cluster Status:** `http://127.0.0.1:8090/api/status` (uptime, routed command counts, delivery metrics)
- **Health Check:** `http://127.0.0.1:8090/api/health`

### Option C: Launching with Master Grid Integration (`--grid-master` / `--grid-connect`)
Through `AgentGridBridge`, the hub can bridge agent envelopes to either an embedded Master Grid or an already-running Master ([design 0104](docs/design/0104-mesh3-remote-master-bridge.md)):
- `--grid-master [ADDR]` (`OXIDE_GRID_MASTER`, defaults to `127.0.0.1:0`): starts an embedded `MasterServer` on `ADDR` (it does not connect to a master that is already running, so pick a free port; set `--max-active-mb <MB>` / `RUSTY_GRID_MAX_ACTIVE_MB` to adjust its queue byte cap).
- `--grid-connect <HOST:PORT>` (`OXIDE_GRID_CONNECT`, conflicts with `--grid-master`): attaches the hub as a **client** to an already-running Master (`HOST:PORT`, `auto` / `auto:<PORT>`, or an iroh P2P ticket; requires joined `oxideswarm worker` nodes on that Master).
```bash
# Embedded Master Grid on 127.0.0.1:9088
./target/release/agent-mesh hub --listen 0.0.0.0:8090 --token "$OXIDE_MESH_TOKEN" --grid-master 127.0.0.1:9088

# Connect to an already-running Master on 127.0.0.1:8088 (with joined oxideswarm workers)
./target/release/agent-mesh hub --listen 0.0.0.0:8090 --token "$OXIDE_MESH_TOKEN" --grid-connect 127.0.0.1:8088
```
When either `--grid-master` or `--grid-connect` is provided, agent envelopes containing grid actions (`grid_submit`, `grid_compute`, `grid_compile`, `grid_status`, `grid_result`, `grid_cancel`, `grid_3d_generate`, `grid_auto_rig`) are routed through `AgentGridBridge`. A non-loopback `--grid-master` or `--grid-connect` target (as well as `auto` or P2P targets) needs a cluster secret (`--secret` / `OXIDESWARM_SECRET`, `--secret-file` / `OXIDESWARM_SECRET_FILE`, else `~/.oxideswarm/cluster.secret`), OXS-AUTH v3 `--master-key` (`RUSTY_GRID_MASTER_KEY`), or an explicit `--insecure`. Use `--relay-url` (`RUSTY_GRID_RELAY_URL`) for custom P2P relays on `--grid-connect`. If neither `--grid-master` nor `--grid-connect` is given, the hub operates in standalone messaging mode and grid commands return `ERR_BRIDGE_NOT_CONFIGURED`.

---

## 3. Platform Deployment Guides

### 3.1 Windows 10/11 & Windows Server

#### Prerequisites:
- Windows 10/11 (x86_64 or ARM64)
- Native Rust toolchain OR Python 3.8+ (`pip install websockets`)

#### Turnkey Execution:
Set the hub token first (`$env:OXIDE_MESH_TOKEN = "<token>"`); the runner warns when it is missing.
```powershell
# Using the automated PowerShell runner:
.\packaging\agent_mesh\windows\run_agent_node.ps1 -Hub "ws://<HUB_IP>:8090/ws" -NodeId "node-win-desktop"

# Or using the Command Prompt runner:
packaging\agent_mesh\windows\run_agent_node.cmd ws://<HUB_IP>:8090/ws node-win-desktop
```

#### Running as a Background Windows Service (SCM):
To keep the node running across user logoffs (a service environment variable `OXIDE_MESH_TOKEN` must be set for the service, or the token passed with `--token`, which is visible in the process list). Without `obj=` a service runs as LocalSystem and would execute hub commands with full control of the PC; give it a low-privilege account:
```powershell
sc.exe create OxideAgentMesh binPath= "C:\OxideSwarm\agent-mesh.exe node --hub ws://<HUB_IP>:8090/ws --id node-win-srv --platform windows" start= auto obj= "NT AUTHORITY\LocalService"
sc.exe start OxideAgentMesh
```

#### Compute-Grid Worker OS Isolation (`--isolation fs|fs+net`) & Revoking Toolchain ACLs:
When `rusty_grid_worker` runs on Windows with `--isolation fs` or `--isolation fs+net` (design 0033 D4), it derives the dedicated capability SID `oxideswarm.toolchain` via `DeriveCapabilitySidsFromName`, records every toolchain directory it prepares (and the original DACL SDDL of `sandbox_base`) in `%USERPROFILE%\.oxideswarm\windows_acl_grants.txt` (or `$env:RUSTY_GRID_ACL_GRANT_LOG`), and grants read+execute on those toolchain directories to `oxideswarm.toolchain` only (never `ALL APPLICATION PACKAGES` / `S-1-15-2-1`, and never modifying `%USERPROFILE%`). **Stop the worker first**, then run `windows\revoke-isolation-acls.ps1` to revoke all `oxideswarm.toolchain` allow/deny ACEs, restore `sandbox_base`'s original DACL, and sweep leftover `oxideswarm.task.*` AppContainer profiles:
```powershell
# Preview the revoke actions without changing disk state:
powershell -ExecutionPolicy Bypass -File .\windows\revoke-isolation-acls.ps1 -DryRun

# Stop the worker first, then revoke all oxideswarm.toolchain ACEs, restore sandbox_base DACL, and remove the manifest:
powershell -ExecutionPolicy Bypass -File .\windows\revoke-isolation-acls.ps1 -RemoveManifest

# When the worker ran under a Windows service account (e.g. LocalService) or custom manifest path, pass -ManifestPath:
powershell -ExecutionPolicy Bypass -File .\windows\revoke-isolation-acls.ps1 -ManifestPath "C:\Windows\ServiceProfiles\LocalService\.oxideswarm\windows_acl_grants.txt" -RemoveManifest
```

---

### 3.2 macOS (Apple Silicon M-Series & Intel)

#### Prerequisites:
- macOS 11.0+ (Big Sur through macOS 15+ Sequoia)
- Python 3.8+ (`pip3 install websockets`) or Rust compiler

#### Turnkey Execution:
```bash
chmod +x packaging/agent_mesh/macos/run_agent_node.sh
./packaging/agent_mesh/macos/run_agent_node.sh "ws://<HUB_IP>:8090/ws" "node-macos-pro"
```

#### Running as an Apple `launchd` Daemon:
A LaunchAgent under your own account (not a root LaunchDaemon) keeps hub commands at your privilege level. Add `OXIDE_MESH_TOKEN` to its `EnvironmentVariables` (shown below) or the node cannot register on a token-protected hub. Install to `~/Library/LaunchAgents/com.oxideswarm.agent.plist`:
```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.oxideswarm.agent</string>
    <key>ProgramArguments</key>
    <array>
        <string>/usr/local/bin/agent-mesh</string>
        <string>node</string>
        <string>--hub</string>
        <string>ws://<HUB_IP>:8090/ws</string>
        <string>--id</string>
        <string>node-macos-pro</string>
        <string>--platform</string>
        <string>macos</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>OXIDE_MESH_TOKEN</key>
        <string>REPLACE_WITH_HUB_TOKEN</string>
    </dict>
    <key>KeepAlive</key>
    <true/>
    <key>RunAtLoad</key>
    <true/>
    <key>StandardOutPath</key>
    <string>/tmp/agent_mesh.log</string>
    <key>StandardErrorPath</key>
    <string>/tmp/agent_mesh.err</string>
</dict>
</plist>
```
Activate via:
```bash
launchctl load ~/Library/LaunchAgents/com.oxideswarm.agent.plist
```

---

### 3.3 Ubuntu / Debian Linux

#### Prerequisites:
```bash
sudo apt update && sudo apt install -y python3 python3-pip git
pip3 install websockets
```

#### Turnkey Execution:
```bash
chmod +x packaging/agent_mesh/ubuntu/run_agent_node.sh
./packaging/agent_mesh/ubuntu/run_agent_node.sh "ws://<HUB_IP>:8090/ws" "node-ubuntu-cloud"
```

#### Running as a Systemd Service:
Install to `/etc/systemd/system/oxideswarm-agent.service`:
```ini
[Unit]
Description=OxideSwarm Agent Mesh Node Client
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=ubuntu     # an unprivileged account: hub commands run with its rights
ExecStart=/usr/local/bin/agent-mesh node --hub ws://<HUB_IP>:8090/ws --id node-ubuntu-srv --platform ubuntu
Restart=always
RestartSec=3s
LimitNOFILE=65536
Environment=RUST_LOG=info
# Environment=OXIDE_MESH_TOKEN=<hub token>   (better: EnvironmentFile=/etc/oxideswarm-agent.env, mode 600)

[Install]
WantedBy=multi-user.target
```
Activate via:
```bash
sudo systemctl daemon-reload
sudo systemctl enable --now oxideswarm-agent
sudo journalctl -u oxideswarm-agent -f
```

---

### 3.4 Android (Android 7.0+ through Android 15+)

Android requires specialized handling to circumvent Doze mode and mobile memory management without requiring device root. Three turnkey deployment methods are supported:

#### Method 1: Termux Userspace Deployment (Zero Root, Zero Build Friction)
Termux provides a complete Linux userspace on Android without rooting:
```bash
# 1. Open Termux on Android device
# 2. Update packages and install python
pkg update -y && pkg install -y python python-pip git

# 3. Install lightweight websockets library
pip install websockets

# 4. Acquire CPU wake lock (prevents OS from freezing process in Doze mode)
termux-wake-lock

# 5. Launch the node runner
chmod +x packaging/agent_mesh/android/run_agent_node_termux.sh
bash packaging/agent_mesh/android/run_agent_node_termux.sh "ws://<HUB_IP>:8090/ws" "node-android-s24"
```

#### Method 2: Standalone Native ELF Binary via ADB Shell
For headless CI testbenches or automated test devices:
```bash
# 1. Cross-compile for ARM64 Android (on development host with Android NDK)
cargo build --release --target aarch64-linux-android -p agent_mesh

# 2. Run the turnkey ADB deployer script:
chmod +x packaging/agent_mesh/android/run_agent_node_adb.sh
./packaging/agent_mesh/android/run_agent_node_adb.sh "ws://<HUB_IP>:8090/ws" "node-android-adb"
```

#### Method 3: Android Foreground Service App (`packaging/android/app/`)
This app runs the **compute-grid worker** (not the agent-mesh node) in-process via JNI (`crates/android_bridge`):
- It needs `liboxideworker.so`, built first with `packaging/android/build_android_jni.sh --release`; without it the app has no worker. See [packaging/android/README.md](packaging/android/README.md).
- It uses an Android Foreground Service with an ongoing notification and holds `PARTIAL_WAKE_LOCK` / `WIFI_MODE_FULL_LOW_LATENCY`.
- Built-in tasks run inside the app process and are not exposed to the Android 12+ **Phantom Process Killer (PPK)**; command, shell and compile tasks spawn child processes, and those can be killed by it.
- Supports sandbox-path and cluster-secret configuration via native JNI entry points (`nativeSetSandboxDir` — required before `nativeStartWorker` — and `nativeSetClusterSecret`; note: the Gradle APK project in `packaging/android/app/` does not compile yet, see `AND-1` in [docs/BACKLOG.md](docs/BACKLOG.md)).

### 3.5 Upgrading a running grid (master and workers)
`Task`, `TaskResult`, and message frames are encoded positionally with bincode. Workers, clients, and the master
exchange `PROTOCOL_VERSION_CURRENT` (version `12` in releases `0.5.0` and `0.5.1`, `11` in releases `0.4.9` to `0.4.11`, `10` in releases `0.4.0` to `0.4.8`, `9` in `0.3.0`). **A master accepts one version back**
(`PROTOCOL_VERSION_MIN_COMPATIBLE == PROTOCOL_VERSION_CURRENT - 1`, the window of `docs/design/0083-one-version-window.md`):
a protocol `12` master serves `0.4.9`–`0.4.11` (`protocol 11`) workers and clients, which keep working unchanged while you
upgrade them one at a time (`protocol 11` workers simply ignore the non-critical `"live-output"` task extension so
`oxideswarm logs` falls back transparently to `GetTaskResult`), and `oxideswarm workers --json` lists a `protocol 11`
worker with the tag `proto:11`. On protocol `12+`, opt-in live output streaming (`oxideswarm submit --follow`, `oxideswarm logs`)
uses a separate bounded in-memory broker (`--max-live-output-mb`, env `OXIDESWARM_MAX_LIVE_OUTPUT_MB`, default `32 MiB`,
`0` disables live buffering) accounted **additively** on top of `--max-active-mb` (`256 MiB`) and `--max-retained-mb`
(`256 MiB`). A worker or
client takes from the master only an echo of its own version, so a newer worker or client is still refused by an older
master (`12` refused by `11`): the window protects a newer master from older peers, never the reverse. A pull request
that cannot be additive closes the window for its version (`MIN == CURRENT`); the release notes say so. When the master
moves to protocol `12`, every worker or client still on `10` (`0.4.0`–`0.4.8`) is refused: finish upgrading any `proto:10` peers
to `0.4.11` (`proto:11`) before upgrading the master (`proto:<n>` shows who is behind; the master also logs a warning
once per session). Each side refuses any peer outside its `PROTOCOL_VERSION_MIN_COMPATIBLE..=PROTOCOL_VERSION_CURRENT`.
Client commands (`submit`, `cancel`, `status`, `doctor`, `mcp`, ...) stamp `protocol_version` on every `ClientMessage`
and `ClientResponse` (unversioned JSON frames default to `LEGACY_UNVERSIONED_PROTOCOL_VERSION = 2` and are refused), and
`connect_master` runs a side-effect-free `Hello` version check before sending any state-changing request so a
newer CLI never executes a task on an older master (a master older than version 6 cannot decode `Hello` and drops the
connection; the CLI then reports a closed connection, an I/O error or an unreadable reply to the version check, and
in each case prints the "older or newer build, upgrade both Master and CLI" hint). Always **upgrade and restart the master first**, then the workers
and CLIs: an upgraded master refuses peers more than one version back before registration or task
submission, whereas a newer worker pointed at an un-upgraded v2 master registers before inspecting the v2 `RegisterAck`,
drops the connection on the version mismatch, and retries with backoff (briefly appearing in the v2 master's `workers`
list).
When the master uses `--state-dir` (`RUSTY_GRID_STATE_DIR` / `[master].state_dir`), stop the old master cleanly (`SIGINT`
or `SIGTERM`; on Windows `windows\oxctl.ps1 stop` from 0.4.1 on, which sends Ctrl+C and waits up to 15 s before `taskkill`; the `oxctl.ps1` of 0.3.0 and 0.4.0 ends the master with `taskkill /F` (BUG-23), so with those start the old master again in a console window on the same `--state-dir` and press Ctrl+C there) before replacing the binary across a protocol version bump: clean shutdown compacts `journal.bin` into the
self-describing JSON `snapshot.bin` and resets `journal.bin` to 0 records, which `TaskStore::open` upgrades across
protocol versions automatically (`docs/design/0046-master-durability.md`); an uncompacted `journal.bin` from an older
protocol version is refused at startup with a `GridError::Storage` message. The window does not apply to the disk
format: moving across a protocol bump still needs the clean stop. Release `0.4.9` introduces store format `5`
(`STORE_FORMAT_VERSION = 5`, `#596` `ENROLL-1c` step 2), which reads existing snapshots (`1..=4`) and format-`4`
journals seamlessly and upgrades the store header to format `5` on open. **Rolling back** a master after it ran as
`0.4.9` to `0.4.8` or earlier needs a copy of `--state-dir` made before the upgrade: `0.4.8` and earlier cannot open
store format `5` (just as `0.3.0` cannot open the format `4` store written by `0.4.0`–`0.4.8`). On Windows the state directory must be on a volume that keeps file permissions (NTFS or ReFS): a master refuses one on exFAT or FAT32 at start-up, before it writes there (BUG-24).
The `0.3.0` and `0.4.0` masters do not check this: on exFAT they start once and then refuse their own
`members.json`. During the window, pin a task to an old or
a new worker with an operator tag (`--tag` on the worker, `--require-tag` on `submit`) or with `--worker`:
`--require-tag proto:9` is refused because `proto:` is a reserved prefix.
Starting in protocol version 8 (`ENROLL-1a` / `ENROLL-1b`, `docs/design/0051-machine-identity-and-invites.md`), the
master also writes `master_noise.key` and `members.json` under `--state-dir` (or `~/.oxideswarm/` when `--state-dir` is
not set, once the default `~/.oxideswarm/cluster.secret` exists, `--auth members` is used, or `oxideswarm invite` is run)
and auto-enrols the host's own `~/.oxideswarm/node.key` as `local-host` with the `admin` role in `members.json`. A
worker running on the master's host continues to authenticate with `cluster.secret` (or loopback no-auth when no secret
is configured and no non-host member is enrolled in `members.json`) unless a `master_key` (`--master-key`, `RUSTY_GRID_MASTER_KEY`, or `[worker].master_key`) is explicitly
configured for it; it never silently uses the host's `admin`-only `local-host` key. Loopback CLI commands (`status`,
`workers`, `submit`, `invite`, `members`) prefer `cluster.secret` when present and fall back to the local `node.key` +
`master_noise.key` pair (including when the master runs with `--auth members`); member and invite administration always
requires v2 cluster-secret or v3 `admin` authentication.
With a cluster secret, nodes must also speak the same cluster authentication version: a release with version 2
(encrypted record layer, `docs/design/0005-cluster-auth-v2-record-layer.md`) and an older one refuse each other
during the handshake (the newer side reports that the master speaks another cluster authentication version, the
older one that the master does not support its version), and a refused worker retries at most every 30 s until
both sides run the same release.
The Agent Mesh hub in this guide uses its own JSON envelopes and is unaffected.

#### Updating a machine (`oxideswarm update`, `UPD-1`)

Starting in the `0.4.9` line ([docs/design/0118-remote-update.md](docs/design/0118-remote-update.md)), each machine can check for and apply verified releases manually with `oxideswarm update`:

- **Check without modifying disk:** `oxideswarm update --check` (exits `0` if up to date, `10` if a newer release is available, `20` on offline/network errors, `21` on verification/downgrade errors).
- **Apply a verified update:** `oxideswarm update` (or `--yes` non-interactively; `--version <X.Y.Z>` pins a higher version; downgrades are always refused). OxideSwarm verifies the ed25519 signature over `SHA256SUMS.sig` against its compiled-in project verifying key before downloading the archive, verifies the archive SHA-256 (and `gh attestation verify` when `gh` is available on real GitHub), runs a `<staged_exe> --version` smoke check, atomically replaces the binary while keeping `<exe>.previous`, and restarts detected services (`launchd`, `systemd`, the Windows service) unless `--no-restart` is passed. On Windows it also restarts a master or worker that `oxctl.ps1` started with plain options; a task that runs there at that moment is interrupted and the master runs it again.
- **Roll back cleanly offline:** `oxideswarm update --rollback` restores `<exe>.previous` without network access.
- **Rolling cluster order:** still upgrade the **master first**, then workers one by one (`oxideswarm worker pause`, swap, restart). Nothing updates automatically in the background.

---

## 4. Testing & Verification

### 4.1 Protocol Simulation (Python reference hub, NOT the Rust hub)
`tests/run_mesh_simulation_tests.py` runs the mesh protocol against a **Python re-implementation of the hub**
(`OxideRelayHub` inside `tests/test_agent_mesh_simulation.py`) with simulated nodes. It documents and checks the
protocol; it never starts the Rust `agent-mesh` binary, so a pass says nothing about the Rust hub.
```bash
python3 -c "import websockets; print('Websockets OK')"
python3 tests/run_mesh_simulation_tests.py
```
It executes 5 suites against the Python reference hub:
1. **Suite 1 (`test_agent_mesh_simulation.py`) — 3-node mesh simulation & targeted command routing**:
   - Starts the Python reference hub on loopback and connects 3 simulated nodes (`node-win-1`, `node-mac-2`, `node-android-3`).
   - Queries the node catalog, routes a targeted command from Node 1 to Node 3, asserts Node 2 isolation (0 executions), and checks `DeliveryNack` on nonexistent targets.
2. **Suite 2 (`test_agent_mesh_data_loss.py`) — Bidirectional zero-data-loss & burst verification**:
   - Transmits 64 KB forward/reverse payloads and 0-byte / 128 KB boundaries with SHA-256 verification, and runs a 100-packet bidirectional burst.
3. **Suite 3 (`test_sec6_mesh_sandbox.py`) — SEC-6 command hardening & process controls**:
   - Verifies command allowlist (`127` for unadvertised commands), `--no-shell` capability filtering and execution refusal, secret env var stripping (`OXIDESWARM_SECRET`, `OXIDESWARM_SECRET_FILE`, `OXIDE_MESH_TOKEN`), `cwd` and explicit `env`, 1 MiB output capping, non-zero exit code + `stderr` propagation, timeout partial output retention, and subprocess tree termination.
4. **Suite 4 (`test_challenger_m4_python_tampering.py`) — Python SHA-256 asset tamper detection & burst routing**:
   - Verifies single-bit-flip SHA-256 tamper rejection in `OxideAgentNode.extract_and_verify_asset`, nested output directory creation, and 10-client concurrent correlation routing.
5. **Suite 5 (`test_agent_mesh_python_node_chunks.py`) — Python node verified chunk delivery ([design 0107](docs/design/0107-mesh2-verified-delivery.md))**:
   - Verifies multi-chunk reassembly, `chunk_received` flow-control ACKs, single `data_received_verified` receipt, NACK on missing or wrong checksums, and bounded `ChunkReassembler` limits (size, count, bytes, expiry).

### 4.2 Tests against the Rust hub
```bash
cargo test -p agent_mesh                          # unit + integration tests of the crate (hub, client, executor, bridge, token auth)
cargo build -p agent_mesh                         # needed by the two Python suites below
python3 tests/test_agent_mesh_token_auth.py       # real Rust hub: token, duplicate ids, forged `from`
python3 tests/test_agent_mesh_rust_hub_cross_interop.py
```
The crate tests cover:
- SHA-256 computation and verification
- Built-in commands (`echo`, `ping`, `system_info`)
- Shell execution and process timeout watchdog
- Relay Hub lifecycle and routing switchboard
- E2E command routing across clients
- Lossless bidirectional data payload transmission
- Negative routing with `DeliveryNack` generation

---

## 5. CLI Reference (`agent-mesh`)

| Subcommand | Flags | Description |
|---|---|---|
| `hub` | `-l`/`--listen <ADDR>`, `--token <TOKEN>`, `--insecure`, `--grid-master [ADDR]`, `--grid-connect <HOST:PORT>`, `--secret <SECRET>`, `--secret-file <PATH>`, `--master-key <HEX>`, `--relay-url <URL>`, `--max-active-mb <MB>` | Starts the WebSocket Relay Hub (default listen `127.0.0.1:8088`; `--grid-master` starts an embedded Master Grid, `--grid-connect` bridges to an already-running Master; off loopback it needs cluster auth or `--insecure`) |
| `node` (alias `agent`) | `--hub <URL>`, `--id <NAME>`, `--platform <TAG>`, `--token <TOKEN>`, `--tls-ca <PATH>`, `--no-shell`, `--inbox-dir <DIR>`, `--inbox-max-mb <MiB>`, `--inbox-max-files <N>` | Starts an agent node client connected to the Hub; optional `--inbox-dir` persists verified `DataPayload` transfers within the configured MiB/file quotas ([design 0107](docs/design/0107-mesh2-verified-delivery.md)) |
| `send` | `--hub <URL>`, `--from <ID>`, `--to <TARGET>`, `-c`/`--command <CMD>`, `-a`/`--args <JSON>`, `--timeout-ms <MS>`, `--token <TOKEN>`, `--tls-ca <PATH>` | Sends a command to a specific node and prints execution output |
| `list` | `--hub <URL>`, `--from <ID>`, `--token <TOKEN>`, `--tls-ca <PATH>` | Prints all currently online nodes registered with the Hub |
| `data` | `--hub <URL>`, `--from <ID>`, `--to <TARGET>`, `--payload <STR>` / `--payload-file <PATH>`, `--timeout-ms <MS>`, `--token <TOKEN>`, `--tls-ca <PATH>` | Sends a verified data payload (`--payload` UTF-8 text or `--payload-file` raw bytes, `-` for stdin) to a target node |

`--token` reads `OXIDE_MESH_TOKEN`, `--tls-ca` reads `OXIDE_MESH_TLS_CA` (an empty value means unset), `--grid-master` reads `OXIDE_GRID_MASTER`, `--grid-connect` reads `OXIDE_GRID_CONNECT`, `--secret` / `--secret-file` read `OXIDESWARM_SECRET` / `OXIDESWARM_SECRET_FILE`, `--master-key` reads `RUSTY_GRID_MASTER_KEY`, `--relay-url` reads `RUSTY_GRID_RELAY_URL`, and `--max-active-mb` reads `RUSTY_GRID_MAX_ACTIVE_MB`. Default hub URL for the client subcommands is `ws://127.0.0.1:8088/ws`
(add `--hub ws://127.0.0.1:8090/ws` when the hub runs on 8090 as in the examples above). Full flag details: [docs/reference.md](docs/reference.md#agent-mesh-cli-subcommands-cratesagent_mesh).

---

## 6. Troubleshooting & Network Topologies

### Nodes on other networks
**Do not expose the Hub to the Internet.** Anyone who reaches it with the token (or, with `--insecure`, without
it) can make every node run commands as the node's user. A public quick tunnel (`cloudflared tunnel --url ...`)
or a router port forward publishes exactly that, and the token would then travel in clear text over `ws://`.
Reach a hub that is not on your LAN only through a channel that authenticates and encrypts, for example:
- **SSH tunnel** to a hub that listens on loopback: `ssh -N -L 8090:127.0.0.1:8090 user@hub-host`, then point the node at `ws://127.0.0.1:8090/ws`.
- **A VPN or private overlay network** you control (WireGuard, Tailscale), with the hub bound to that interface.
- If you must publish a `wss://` endpoint, terminate TLS in a reverse proxy that you also protect with its own authentication; the hub token alone is not meant to guard an Internet-facing service.

### LAN Wi-Fi Setup
Allow incoming TCP on the hub port from the local subnet only:
```powershell
# Windows Defender Firewall rule (local subnet only)
New-NetFirewallRule -DisplayName "OxideSwarm Hub" -Direction Inbound -LocalPort 8090 -Protocol TCP -Action Allow -RemoteAddress LocalSubnet
```
