# OxideSwarm security model

This page says what OxideSwarm protects, what it deliberately does not, which port exposes what, and how to
handle the shared cluster secret. It describes the code as it is in this repository; anything planned is
marked "not implemented".

To check that a release archive is intact and was built by this repository's workflow, and from which commit,
compare it with `SHA256SUMS` and run `gh attestation verify <ARCHIVE> --repo DuongNAD/OxideSwarm`
([reference, Install](reference.md#install)).

No independent security review of OxideSwarm has been published. The cluster handshake, the record layer and
the task isolation rest on the project's own tests, fuzz targets and design records; libraries such as `snow`
may have been reviewed, but the way this project combines them has not (LV-6, Q34,
[design 0088](design/0088-evaluation-of-2026-11-17-and-what-finished-means.md)).

## 1. In one paragraph

A master hands arbitrary commands (shell scripts, programs, compile jobs) to workers, and workers run them
with the rights of the account they were started under. Whoever can talk to the master's cluster port as a
valid peer can therefore run code on every worker, and whoever can impersonate the master can run code on
every worker that follows it. OxideSwarm closes both doors with a **shared cluster secret**: a client or
worker must prove it holds the secret before the master accepts anything from it, and the master must prove
it holds the secret before a worker or client obeys or trusts it. The secret **authenticates** both sides
(cluster authentication version 2, `crates/core/src/cluster_auth.rs`) and keys an **AEAD record layer**: after
the handshake every frame of the connection is a ChaCha20-Poly1305 record (`0x04`), so someone on the path can
neither read the traffic nor alter, inject, replay or reorder it. P2P/QUIC (`--p2p`) adds iroh's TLS underneath.

## 2. Threat model

| Considered | How it is handled |
| :--- | :--- |
| Another host on the same LAN / Wi-Fi sends `SubmitTask` to the cluster port | Refused: the handshake runs before the first message and a peer without the secret gets a generic `authentication failed/required` reply. |
| A rogue host answers `--master auto` (UDP beacon) or sits at the master's address | The worker/CLI verifies the master's proof of the secret. Without a secret they refuse to connect to a remote, auto-discovered or P2P-ticket master unless `--insecure` is given. |
| Someone learns a P2P ticket (it is an address, not a credential) | The same handshake runs inside the QUIC stream; the ticket alone is not enough. |
| A web page in your browser calls `http://127.0.0.1:8080` (CSRF / DNS rebinding) | The dashboard is same-origin only (no permissive CORS), every route except the public shell and discovery/rendezvous routes (`GET /`, `GET /api/discovery/probe`, `GET /api/rendezvous/master`, and `POST /api/rendezvous/register`; see section 6) needs a token, and the dev bypass checks the peer, the `Host` header, `X-Forwarded-*` and `Origin`. |
| A leaked dashboard / agent-mesh token | Rotate it (section 5). Dashboard tokens derived from the cluster secret change when the secret changes. |
| Someone on the network path reads, alters or injects cluster traffic (for example an `AssignTask` to a worker) | Every frame after the handshake is an AEAD record (`0x04`) with its own key per direction and a sequence number. A forged, altered, injected, replayed, reordered or reflected frame makes the receiver drop the connection, and nothing in it is acted on (`AeadReaderSession`). Over `--p2p` iroh's TLS comes on top. |
| A peer that runs an older release (cluster authentication version 1, which does not guarantee the record layer) | Refused during the handshake (`unsupported auth version`); there is no unencrypted fallback. Upgrade every node, master first (`DEPLOYMENT.md` section 3.5). |
| A task tries to read `cluster.secret`, another task's sandbox, the blob cache or personal folders on an isolated worker (`--isolation fs` or `--isolation fs+net`) | Blocked by OS-level task isolation ([design 0033](design/0033-os-level-task-isolation.md)): Seatbelt (`sandbox-exec`) on macOS, Landlock + seccomp (plus `CLONE_NEWUSER\|CLONE_NEWNET` under `fs+net`) on Linux, and a per-task Win32 AppContainer (`CreateAppContainerProfile`) + NTFS DACLs + a per-task private Desktop on Windows (`FEAT-3c`). `cargo` and `--workspaces` also run inside the Windows AppContainer (`FEAT-3d`) on a worker that is not elevated; an elevated Windows worker cannot run `cargo` under isolation and drops `tool:cargo` (section 7). |

| Not considered / not provided | Consequence |
| :--- | :--- |
| Unauthenticated loopback plain TCP traffic | Local development runs without a secret continue to use plaintext `0x01` / `0x02` frames for loopback performance and ease of debugging. |
| A malicious or compromised cluster member (anyone holding the secret) | Members are mutually trusted: a holder can submit tasks to all workers. There is no per-user permission model on the cluster port. |
| Sandboxing of tasks by default (`--isolation off`) | With the default `--isolation off`, a task (including a shipped `mapreduce --mapper` / `--reducer` script or `--map-cmd` / `--reduce-cmd` stage) runs unconfined as the worker's OS account. Its "sandbox" is a per-task working directory, not an OS container, so it can read everything that account can read, **including the worker's cluster secret file** (and, on Linux, the worker's environment through `/proc`). The secret variables (`OXIDESWARM_SECRET`, `OXIDESWARM_SECRET_FILE`, `OXIDE_MESH_TOKEN`) are not *passed on* to task processes, but use a secret *file* anyway, and pass `oxideswarm worker --isolation fs` or `--isolation fs+net` (and `submit --require-isolation fs` or `--require-isolation fs+net`, which sets `require:iso=<level>`) to enforce OS-level task isolation (section 7). |
| Denial of service | A peer that cannot authenticate is cut off after a 5 s handshake timeout and a 250 ms penalty delay, but there is no rate limiting or quota. |
| Replay across machines of recorded TCP sessions | Each handshake uses fresh 32-byte nonces from both sides, so a recorded handshake cannot be replayed; encrypted frames carry sequence counters preventing replay. |
| Traffic analysis, cut connections, forward secrecy | Frame sizes and timing stay visible, and someone on the path can always break a connection (the peers see a disconnect and reconnect). All keys derive from the cluster secret and the handshake nonces, which travel in clear: whoever records a session and later obtains the secret can decrypt it. Rotate the secret when a machine that held it is lost (section 5). |

## 3. The cluster secret

* A random value of at least 16 bytes; the generated one is 32 bytes, stored as one line of lowercase hex
  (64 characters). It is never logged or printed except by `oxideswarm secret show`.
* Default location `~/.oxideswarm/cluster.secret` (`%USERPROFILE%\.oxideswarm\cluster.secret` on Windows),
  created with mode `600`.
* **A master that is reachable beyond its own machine (non-loopback `--listen`, or `--p2p`) creates this file
  on its first start** and prints where it is and how to copy it. A master bound to loopback only (the
  default `127.0.0.1:8088`) needs no secret. `oxideswarm master --insecure` starts an exposed master without
  one and prints a warning on every start; do not use it outside an isolated test network.
* Resolution order on every machine (first hit wins; an unreadable or malformed source is an error, never a
  silent fall-back to something weaker):
  `--secret <hex>` (visible in the process list; avoid) > `--secret-file PATH` > `OXIDESWARM_SECRET` >
  `OXIDESWARM_SECRET_FILE` > the `secret` / `secret_file` key of the config file > the default file.

```bash
oxideswarm secret generate            # new random secret in ~/.oxideswarm/cluster.secret (refuses to overwrite)
oxideswarm secret generate --force    # replace it: every other machine must then get the new file
oxideswarm secret generate --out ./cluster.secret
oxideswarm secret show                # print the secret this machine would use
oxideswarm secret show --dashboard-token   # print the derived dashboard login token (section 6)
```

**Moving the secret to another machine** (workers, other clients) needs a channel you trust. Copy the *file*:

```bash
scp user@master:~/.oxideswarm/cluster.secret ~/.oxideswarm/cluster.secret   # Mac / Linux / Termux (pkg install openssh)
chmod 600 ~/.oxideswarm/cluster.secret
```

On Windows a secret or key file that OxideSwarm creates is private from the first byte (a protected ACL for you, SYSTEM and Administrators). A file you copy in yourself inherits the folder's ACL, which on a default home folder lets every local account read it. OxideSwarm warns at load; fix it with `icacls "%USERPROFILE%\.oxideswarm\cluster.secret" /inheritance:r /grant:r "%USERNAME%:F" SYSTEM:F Administrators:F`.

On Windows use `scp` from the built-in OpenSSH client or carry the file on a USB stick to
`%USERPROFILE%\.oxideswarm\cluster.secret`. Do not paste it into chat, e-mail or a cloud-synced folder
(`scripts/sync_network` writes into one, so never put the secret there). Showing it as a QR code is not
implemented.

## 4. What each port exposes

| Port | Where it listens | What it exposes | Protection |
| :--- | :--- | :--- | :--- |
| **8088/tcp** (cluster) | `127.0.0.1` by default; `0.0.0.0` only with `--listen 0.0.0.0:8088` (what `switch_role.sh master` and `windows\start_master.cmd` pass) | Worker registration, task submission, status. This is the port that runs code on your workers. | Mutual cluster-secret handshake (OXS-AUTH v2) or per-machine Noise `IK` handshake (OXS-AUTH v3, [design 0051](design/0051-machine-identity-and-invites.md)); a version 1 peer is refused; post-handshake traffic is encrypted via ChaCha20-Poly1305 (`0x04`) using directional session keys (unauthenticated loopback fallback uses plaintext `0x01`/`0x02`). |
| **8080/tcp** (dashboard) | Loopback unless `--web-ui-addr` says otherwise (the launchers pass `--web-ui-addr 127.0.0.1:8080`, or `0.0.0.0:8080` only when you ask for phone / LAN access) | Web UI, REST (`/api/*`), WebSocket `/ws`, SSE. Can submit and cancel tasks, and (with `Admin` scope) manage enrolled members, pending enrollments, and invites (`/api/members*`, `/api/invites*`). | Bearer token / `X-API-Key` / `?token=` for all routes except `GET /`, `GET /api/discovery/probe`, `GET /api/rendezvous/master`, and `POST /api/rendezvous/register` (section 6); `Admin` scope required on all `/api/members*` and `/api/invites*` endpoints; same-origin only. |
| **`oxideswarm mcp` (stdio only)** | No listening network port (`--sse` was removed in `SEC-1`). Spawned as a local child process by a coding client (`guides/mcp-client-setup.md`). | JSON-RPC 2.0 MCP tools (`status`, `workers`, `submit`, `shard`, `task_result`, `task_logs`, `cancel`, `doctor`, `workspaces`, `plan_snapshot`, `task_claim`, `task_renew`, `task_release`, `verify`) that talk to the master's cluster port (`8088/tcp`) and local git/plan files. | Uses the same fail-closed client secret policy as `status`: a non-loopback or `auto` master without a secret exits with code `6` before reading `stdin` unless `--insecure` is given, and `./rusty-grid.toml` / `./rusty-grid.json` in the working directory are skipped unless `--config` or `RUSTY_GRID_CONFIG` is passed explicitly. |
| **Local worker control endpoint** (Unix socket / Windows named pipe) | Local IPC only: `control.sock` or `<name>.control.sock` under `$XDG_RUNTIME_DIR/oxideswarm/`, `$OXIDESWARM_HOME/`, or `~/.oxideswarm/` (mode `0600` in a `0700` dir, fallback `/tmp/oxs-<uid>/`) on Unix; `\\.\pipe\oxideswarm-<user>-<name>` on Windows (`crates/worker/src/control.rs`). | Local `oxideswarm worker status\|pause\|resume\|limits` and `oxideswarm-tray` queries/controls (`NET-9a`, `TRAY-1`, [design 0113](design/0113-contributor-controls.md), [design 0112](design/0112-tray-app-for-contributors.md)). | Same-OS-user enforcement: peer UID check on Unix sockets; owner-only DACL plus client-side server-SID verification (`verify_pipe_server_same_user`) on Windows named pipes; bounded `8 KiB` JSON-line frames and 5 s I/O timeout. |
| **8090/tcp** (`oxideswarm rendezvous`, optional) | `127.0.0.1:8090` by default unless `--listen` says otherwise (`crates/cli/src/rendezvous_cmd.rs`) | Standalone HTTP rendezvous registry storing keyed `RendezvousLease` records (`FEAT-7`, [design 0066](design/0066-usable-rendezvous-discovery.md)). | Deterministic Ed25519-keyed slots and MAC-verified `p2p_ticket`; read authentication required for non-redacted reads when configured. |
| **8080/tcp** on a *worker* | `127.0.0.1` when the worker targets a loopback master (`127.0.0.1`, `[::1]`, `localhost`), or all interfaces (`0.0.0.0`) otherwise; disable with `oxideswarm worker --no-portal` (`RUSTY_GRID_NO_PORTAL=1` or `no_portal = true` under `[worker]`). If the port is taken, e.g. by a master on the same machine, the portal just does not start. | A tiny "standby" page and `/api/status` that say which master this worker follows and redirect browsers to it. | None. It only reveals the master's address. |
| **8089/udp** | Loopback (`127.0.0.1`, answering local unicast probes only without broadcasting) when the master listens on loopback; `0.0.0.0` (broadcasting / answering on the LAN) when `--listen` is non-loopback | Discovery beacon (`--master auto`): the master's cluster address and, only if the dashboard listens on a non-loopback address, its URL (empty otherwise). | With a secret the beacon carries a MAC and workers/clients ignore beacons without a valid one. Not encrypted. |
| **8087/udp** (and ephemeral TCP) | `0.0.0.0` only while an `oxideswarm invite --code` (max 10 min) or `oxideswarm handover give` process is running | Answers nameplate-matching discovery queries (`oxs-pair-query` for pairing; `oxs-handover-query` for handover) with the ephemeral TCP port; the TCP port delivers one invite or performs one master handover after mutual SPAKE2 confirmation. | Domain-separated SPAKE2 over Ed25519 (`oxs-pair-*` vs `oxs-handover-*`, so an invite code can never start a handover), single-guess burn rule on any mismatch/timeout/close, mandatory 6-digit check-code `[y/N]` approval with no skip flag, plus ChaCha20-Poly1305 AEAD (`0x04` record layer keyed by a fresh 32-byte secret for handover data; [design 0052](design/0052-short-code-pairing.md), design 0127). |
| iroh QUIC (UDP, random port) + HTTPS to the public n0 relay servers | Outbound from master and workers when `--p2p` is on | The P2P transport used for machines on different networks. The master identity key is `~/.oxideswarm/master_key.bin`. | TLS from iroh **plus** the cluster-secret handshake inside the stream. Needs outbound Internet. |
| **8085/tcp** | `scripts/sync_network` only | An HTTP `/ping` reachability probe. Not part of the grid. | None. Stop it when you are done. |
| agent-mesh hub (**127.0.0.1:8088** by default) | Loopback unless `--listen` says otherwise | WebSocket relay that lets registered nodes run advertised commands (`echo`, `ping`, `system_info`, `sha256_verify`, `shell_exec`). | Shared hub token (`--token` / `OXIDE_MESH_TOKEN`). A non-loopback `--listen` without a token is refused unless `--insecure`. `ws://` is not encrypted. Nodes can disable shell execution via `--no-shell`. |

### Agent Mesh Security Boundaries and Limitations

- **No OS Sandboxing**: Agent mesh nodes run commands with the privileges of the node's OS user. Commands have access to the local filesystem and network.
- **Environment Sanitization vs File Access**: Child processes do not inherit the 3 cluster and mesh secret variables (`OXIDESWARM_SECRET`, `OXIDESWARM_SECRET_FILE`, `OXIDE_MESH_TOKEN`). However, environment stripping only blocks inheritance from the parent process; a command run via `shell_exec` can still read `~/.oxideswarm/cluster.secret` or inspect `/proc`. Only `--no-shell` closes the arbitrary command execution path.
- **Master Grid Integration (`--grid-master` / `--grid-connect`)**: Starting a hub with `--grid-master` (embedded master) or `--grid-connect` (remote master client, [design 0104](design/0104-mesh3-remote-master-bridge.md)) enables `grid_*` task dispatching (`grid_submit`, `grid_compute`, `grid_compile`, `grid_status`, `grid_result`, `grid_cancel`, `grid_3d_generate`, `grid_auto_rig`). Non-loopback targets require cluster authentication (`--secret`, `--secret-file`, `--master-key`, or default `~/.oxideswarm/cluster.secret`) unless `--insecure` is set. The `--no-shell` flag on a mesh node does not disable grid compute/shell tasks dispatched to grid workers.

The agent-mesh hub and the grid master both default to port 8088. Run them on the same machine only with
different ports (for example `agent-mesh hub --listen 127.0.0.1:8090`).

Open the cluster port on your firewall only for the networks that should reach it, and never forward 8088
(or 8080) from the Internet. For machines on other networks use `--p2p`, which needs no inbound port.

## 5. Rotation and revocation

* **Cluster secret.** On the master: `oxideswarm secret generate --force`, copy the new file to every worker
  and client, restart the master and the workers (a running process keeps the secret it started with; there is
  no hot reload). From that moment the old secret is useless and so is the dashboard token derived from it.
  Do this whenever a machine that had the secret is lost, sold or suspected of compromise.
* **Enrolled machine.** `oxideswarm members revoke <ID>` or the dashboard **Members** tab (`POST /api/members/{name_or_id}/revoke`, an admin) removes the member from `members.json`
  and records its key as revoked, so its next OXS-AUTH v3 handshake is refused. At the same moment the master
  closes every connection the member holds, on every lane: its worker sessions (TCP, or both QUIC lanes) and
  its client connections over TCP or a P2P `STREAM_CLIENT` stream (CLI commands such as a waiting
  `submit --wait`, blob connections, MCP). All queued, scheduled, retrying, and running tasks submitted by
  that member over OXS-AUTH v3 are cancelled (broadcasting `CancelTask` to executing workers; submitter
  attribution persists across master restarts in store format 5, `ENROLL-1c` step 2, [design 0051](design/0051-machine-identity-and-invites.md) D5),
  and tasks running on the revoked member's own workers go back to the queue at once,
  without the session-resume hold and without their checkpoints. Under `--auth both` a revoked machine that also
  holds the cluster secret can still connect over v2: rotate the secret as above or run the master with
  `--auth members`.
* **Owner device (`members.json` `owner_keys`, design 0130 D2).** Up to two enrolled `admin` devices can be marked locally at the machine of the master with `oxideswarm members owner <NAME|ID>` (and cleared with `oxideswarm members owner --clear <NAME|ID>`). Once an owner device is set, creating an `admin` invite, approving an `admin` enrollment, and revoking or renaming an `admin` require an owner key or the master machine's own key; other `admin` members, cluster-secret (v2) clients, and the dashboard are refused. An owner device can never be revoked or renamed from afar (not even by another owner), and the last `admin` can never be revoked. **Limit:** anyone who can use the OS account of the master on the master's machine holds every key on disk and can do everything; the owner's device is the highest device *on the network*, and the master's machine is also the way back when the owner's device is lost.
* **P2P identity.** The ticket of a P2P master is stable because `~/.oxideswarm/master_key.bin` persists. To
  invalidate every ticket ever shown, delete that file (or start with `--ephemeral-key`) and restart; the next
  start issues a new identity and ticket. The cluster secret is still what actually protects the master.
* **agent-mesh hub token.** Restart the hub with a new `--token` / `OXIDE_MESH_TOKEN` and restart every node.
* **Moved old master (`oxideswarm handover`).** During a master handover (design 0127, [move-the-master guide](guides/move-the-master.md)), cluster keys (`master_noise.key`, `cluster.secret`, `master_key.bin`) leave the old machine only after mutual SPAKE2 proof and mandatory check-digit `[y/N]` approval on the old machine, and the old master is signalled locally via `<state_dir>/handover.request` (never over the network). **Until you run `oxideswarm handover retire` on the old machine, both machines hold the cluster keys** and a snapshot backup (`snapshot.moved-<epoch>.bin`), so a stolen old disk could still impersonate the cluster (true of any master backup). Once all workers have moved off the signpost, stop the signpost and run `oxideswarm handover retire --state-dir <DIR>` to delete the cluster keys and old state while keeping `node.key`. Workers and clients follow a signpost `[oxs-moved v1 ...]` redirect only over an authenticated handshake, require a strictly higher handover epoch (`master-epoch=<n>`), and verify the same cluster key or secret on the new address before sending any message.
* **`--auth-token TOKEN:NAME:SCOPES`** tokens passed to `master` live only in that process; restart without
  the flag to drop them.

## 6. The dashboard token

`oxideswarm secret show --dashboard-token` prints a 64-hex-character **Admin** token derived from the cluster
secret (`HMAC-SHA256(secret, "oxs1-dashboard-admin")`). The dashboard shows a login prompt on any `401`; paste
the token there (kept in `sessionStorage`, sent as `Authorization: Bearer`). The same token works for
`curl -H "Authorization: Bearer <token>" http://HOST:8080/api/status`.

Extra tokens with a narrower scope can be registered when starting the master:
`--auth-token <token>:<name>:<scopes>` where scopes are a comma-separated list of `observer`, `worker`,
`submitter`, `admin` (for example `--auth-token phone123:phone:observer` for a read-only phone view).

Public routes on the dashboard listener (`8080/tcp`) that do not require a dashboard token:

* `GET /`: serves the static SPA shell HTML (contains no cluster state).
* `GET /api/discovery/probe?nonce=<32-hex-chars>`: HTTP discovery fallback returning a `MasterBeacon` (cluster
  address, web UI URL, hostname, worker count). Requires a 16-byte (32-hex-character) `nonce` query parameter;
  the answer is signed with the cluster secret when the master has a secret.
* `GET /api/rendezvous/master`: returns the active `RendezvousLease` (cluster address, web UI URL, hostname,
  worker count, TTL, and HMAC signature). Unauthenticated reads redact `p2p_ticket` (`None`); callers presenting
  a valid `observer` (or higher) token receive the full lease.
* `POST /api/rendezvous/register`: updates the rendezvous lease. When the master has a cluster secret, the lease
  must carry a valid `ClusterSecret` HMAC signature; a master started without a cluster secret accepts unsigned
  lease writes.

Listener and bypass policy:

1. **A bare loopback master** (`oxideswarm master`) serves its dashboard on `http://127.0.0.1:8080` for the
   local user; if it asks for a token anyway, use the command above or start with `--dev`. A master in
   `--auth members` mode that is reachable beyond loopback (or uses `--p2p`) has no cluster secret and gets no
   such implicit access, because local Admin could mint invites: start it with `--dev` to use the local
   dashboard.
2. **The dashboard only listens on a non-loopback interface when `--web-ui-addr` says so explicitly**
   (for example `--web-ui-addr 0.0.0.0:8080` or `switch_role.sh master --dashboard-lan`). Binding the cluster port
   to `0.0.0.0` does not publish the dashboard.
3. **The dev bypass (`--dev`, or `OXIDE_DEV_MODE=1|true`) never applies when the dashboard listener is bound to
   a non-loopback address.** Even on loopback it needs all of: a loopback peer, a loopback `Host` header, no
   `X-Forwarded-*` header and an absent or loopback `Origin`.

The dashboard is served over plain HTTP: its token crosses the network in clear text. Use it on the LAN you
trust, through a VPN / SSH tunnel (`ssh -L 8080:127.0.0.1:8080 master`), or keep it on loopback.

## 7. Who runs the tasks

Tasks inherit the identity (and the environment) of the worker process. The shipped installers therefore do
not use the most powerful account:

| Installer | Runs the worker as | Override |
| :--- | :--- | :--- |
| `packaging/macos/install_mac_daemon.sh` (LaunchDaemon) | The user who ran `sudo` (or `--user NAME`); asks when it cannot tell. The plist has a `UserName` key. | `--run-as-root` (prints a warning) |
| `packaging/windows/install_windows_service.ps1` | The virtual service account `NT SERVICE\OxideSwarmWorker`, no password. | `-ServiceAccount LocalService`, or `-ServiceAccount LocalSystem -AcceptSystemRisk` |
| Termux (`start_worker.sh`) / Android app | The app or Termux user (an unprivileged Android UID) | none |
| `packaging/usb/install.sh`, `packaging/usb/install.ps1` | The user who runs them (state in `<InstallRoot>/home` via `OXIDESWARM_HOME`; `--isolation fs` by default on macOS/Linux, opt-in `-Isolation fs` on Windows, [design 0055](design/0055-usb-kit-windows-isolation.md)) | `--isolation off\|fs` (`-Isolation off\|fs`) |
| `switch_role.sh`, `windows\*.cmd` | The user who runs them | n/a |

A dedicated, otherwise empty account is better still. By default (`--isolation off`), whatever the account can
read or write, every task can read or write; pass `--isolation fs` or `--isolation fs+net`
([design 0033](design/0033-os-level-task-isolation.md)) to confine tasks at the OS level. Do not run an
unisolated worker on a machine whose files you would not hand to every member of the cluster, and do not use
your everyday account on a PC with credentials you care about unless you trust every holder of the secret or
enable `--isolation fs` / `--isolation fs+net`.

What the worker does limit, so that tasks stay out of the owner's way:

| Resource | Behaviour |
| :--- | :--- |
| CPU priority | Task processes run at below-normal priority (`nice 10`; `BELOW_NORMAL_PRIORITY_CLASS` on Windows). `--task-priority normal\|below-normal\|idle` or `RUSTY_GRID_TASK_PRIORITY` changes it. |
| Concurrency | Without `--max-concurrency` or `--cores`, a worker runs `cores - 1` tasks at once (at least 1). `--cores N` offers N; `--max-concurrency N` sets the limit directly. |
| Wall-clock time | The task's `timeout_secs` (default 60 s). |
| Process tree | Each task leads its own process group (`killpg` on Unix) or Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` created via `CREATE_SUSPENDED`, falling back to `taskkill /F /T` if job assignment fails). Timeout, cancellation, the end of the task and a graceful worker shutdown kill the whole process group or Job Object. If the worker process itself crashes or is killed with `SIGKILL`, Windows Job Objects terminate the child tree when job assignment succeeded, and on Unix (`Linux`, `macOS`, `Android`) a double-forked lifeline-pipe supervisor kills the task process group (`SIGTERM` then `SIGKILL`), any delegated Linux cgroup v2 leaf, and `setsid()` survivors matching the per-attempt `RUSTY_GRID_RUN_TOKEN` ([design 0031](design/0031-containment-after-worker-crash.md)). |
| OS task isolation | `--isolation off\|fs\|fs+net`, `RUSTY_GRID_ISOLATION`, or `isolation` under `[worker]` ([design 0033](design/0033-os-level-task-isolation.md); default `off`). A worker advertises `iso:<level>` (`off < fs < fs+net`) and tasks can require a minimum level with `submit --require-isolation fs\|fs+net` (`require:iso=<level>`). At start-up `verify_isolation_support` runs a self-check and refuses to start if the OS mechanism is unavailable (a worker never runs unsandboxed when isolation was requested). On **macOS**, tasks run under `/usr/bin/sandbox-exec` with a generated Seatbelt profile. The macOS profile denies every Mach/XPC service lookup except `com.apple.MTLCompilerService` (Metal shader compilation for GPU tasks) and launchd job creation (`SEC-12`; `launchctl submit`, `open -a` and `osascript` start nothing outside the sandbox, a hard link to a secret stays unreadable), but it is still a denylist inside `(allow default)`: reads of system paths, IOKit and other operations stay open, and user names resolve to numeric uids inside the task. On **Linux**, a `pre_exec` hook applies a Landlock filesystem allowlist and a seccomp filter (plus `unshare(CLONE_NEWUSER\|CLONE_NEWNET)` under `fs+net`). On **Windows** (`FEAT-3c`, `crates/worker/src/isolation.rs`), each task runs in a per-attempt Win32 AppContainer (`CreateAppContainerProfile`, `oxideswarm.task.<worker8>.<run_token>`) on a per-task private Desktop (`ox_desk_<pid>_<run_token>`) with capability SID `oxideswarm.toolchain` (granted read+execute on toolchain roots at worker start-up and logged to `RUSTY_GRID_ACL_GRANT_LOG`, `<OXIDESWARM_HOME>/windows_acl_grants.txt`, or `~/.oxideswarm/windows_acl_grants.txt` for reversible cleanup via `windows/revoke-isolation-acls.ps1` and `packaging/usb/uninstall.ps1`, [design 0055](design/0055-usb-kit-windows-isolation.md)), internet/LAN capability SIDs under `fs` and zero network capabilities under `fs+net`, and bare command names resolve against `%SystemRoot%\System32` and `Git\cmd` / `Git\bin` before MSYS2 `Git\usr\bin` (`BUG-18`, because `msys-2.0.dll` cannot initialize inside an AppContainer). Across all three platforms, isolated tasks can read and write only their own task sandbox (plus `<ws>/tree` and `<ws>/tmp` for `--workspaces`) and cannot read `~/.oxideswarm/cluster.secret`, other tasks' sandboxes, the blob cache, or personal folders. On Windows, `cargo` and `--workspaces` run inside the AppContainer (`FEAT-3d`) when the worker is not elevated; an elevated worker logs a warning and drops `tool:cargo`, because the kernel refuses the `NUL` device to its tasks (design 0033 D4). |
| Memory, disk | **Not limited.** A task can use all the RAM and fill the disk of the account it runs as. |
| Sandbox directory | `--sandbox-base-dir`, else `RUSTY_GRID_SANDBOX_BASE_DIR` (used as given on Unix; checked on Windows), else `<TMPDIR or the platform temp dir>/rusty_grid-<euid>/sandboxes` on Unix (`<euid>`: the worker's effective user id) and `<temp>\rusty_grid\sandboxes` on Windows. On Unix the worker creates `rusty_grid-<euid>` with mode 700 and refuses it when it is a link, belongs to another user or is open to other users, or when the temp dir that holds it lets others rename it. On Windows the worker creates every sandbox base and workspace root (and any missing ancestors) with a protected owner-only DACL, refuses reparse points, non-ACL volumes, untrusted owners, rename-capable ancestors and foreign write grants, and warns once on foreign read-only grants. Both platforms check at start-up and again before each task touches the base: before reclaiming a leftover sandbox, before fetching input files, before opening the blob cache or `.locks`, and before creating the sandbox ([design 0021](design/0021-private-default-sandbox-base.md)). The worker refuses to start, with the fix in the message, when the sandbox directory cannot be written or is unsafe (on Android pass the app's cache dir). |

## 8. Files that contain secrets

| File | Contains | Mode |
| :--- | :--- | :--- |
| `~/.oxideswarm/cluster.secret` | the cluster secret | 600; on Windows a protected ACL for the current user, SYSTEM and Administrators, set at creation, with a warning at load when the ACL is wider ([design 0047](design/0047-windows-private-files.md)) |
| `~/.oxideswarm/node.key`, `~/.oxideswarm/master_noise.key` (or `<state_dir>/...`) | per-machine X25519 static private keys for OXS-AUTH v3 Noise `IK` (`crates/core/src/noise_auth.rs`, [design 0051](design/0051-machine-identity-and-invites.md)) | 600, in a 700 directory; protected owner-only ACL on Windows (design 0047); never logged or printed |
| `<state_dir>/members.json` (or `~/.oxideswarm/members.json`) | enrolled member public keys, roles, optional `owner_keys` (0–2 owner device public keys, design 0130 D2), worker-id claims, active invite secrets/hashes, and revoked key fingerprints ([design 0051](design/0051-machine-identity-and-invites.md)) | 600, in a 700 directory; protected owner-only ACL on Windows |
| `<state_dir>/owner.request`, `<state_dir>/owner.result` (transient) | local-only IPC written by `oxideswarm members owner` and consumed on the running master's reaper tick (design 0130 D2); never accepted over the network | 600, in a 700 directory; protected owner-only ACL on Windows; symbolic links and reparse points are refused |
| `~/.oxideswarm/master_key.bin` | the P2P node identity of a master | 600 (enforced on creation and tightened at startup by `server.rs`); on Windows the same protected ACL as the secret, with a warning at load (design 0047) |
| a join token (`oxideswarm secret join-token`, `oxs1-join:...`) | the cluster secret and the master address, wrapped in base64 and an integrity tag; **as sensitive as the secret itself** | never written to a file by OxideSwarm and never logged. `oxideswarm join` reads it from standard input only and refuses it as an argument; do not paste it into chat, e-mail, tickets or logs ([design 0048](design/0048-join-token.md)) |
| `~/.oxideswarm/remote-worker.toml` (`connect_remote.sh`) | a P2P ticket and the path of the secret file | 600 |
| `/etc/oxideswarm/worker.toml`, `/etc/oxideswarm/cluster.secret` (macOS daemon) | ticket / master address, secret copy | 600, owned by the service account |
| `C:\ProgramData\OxideSwarm\rusty-grid.toml`, `cluster.secret` (Windows service) | ticket / master address, secret copy | ACL: SYSTEM, Administrators, the service account |
| `~/.oxideswarm/worker_id.<name>` (or the file named by `RUSTY_GRID_WORKER_ID_FILE`) | the id a named worker keeps across restarts; a worker without a name or id file gets a new id at each start. It is an identity, not a credential: the cluster secret is what admits a worker. Two workers with the same id displace each other at the master, so give each worker that shares a home directory its own `--name` | 600, in a 700 directory |
| `<state_dir>/snapshot.bin`, `<state_dir>/journal.bin` (`master --state-dir` / `RUSTY_GRID_STATE_DIR`) | full `Task` and `TaskResult` payloads in plaintext, including task `env` variables, `stdin`, inline `staged_files`, `stdout`, and `stderr`. Do not pass long-lived secrets in task `env` or `stdin` on unencrypted disks ([design 0046](design/0046-master-durability.md)) | 600, in a 700 directory on Unix (`store.lock` prevents concurrent writers) |
| `<state_dir>/handover.json`, `<state_dir>/handover_seen.json`, `<state_dir>/snapshot.moved-<epoch>.bin` (`oxideswarm handover`) | handover state/epoch/target addresses, redirected worker IDs (up to 4,096), and pre-move plaintext queue snapshot kept until `oxideswarm handover retire` (design 0127) | 600, in a 700 directory on Unix; protected owner-only ACL on Windows (removed by `handover retire`, which keeps `node.key`) |
| `~/.oxideswarm/run/*.log` | worker / master logs (no secrets, but the master log shows addresses) | 700 directory |

Tickets and secrets are never put on a command line by the shipped launchers, in a `LaunchDaemon` plist or in
the Windows registry. If you pass `--secret` or `--p2p-ticket` yourself, they are visible to every local user
in the process list.

## 9. Reporting a problem

* **Security vulnerabilities (private route):** Do **not** open a public issue for a security vulnerability. Report it privately through **GitHub Private Vulnerability Reporting** ([`https://github.com/DuongNAD/OxideSwarm/security/advisories/new`](https://github.com/DuongNAD/OxideSwarm/security/advisories/new), under **Security -> Report a vulnerability** in the repository) so the issue can be fixed and disclosed responsibly. Maintainers aim to send an initial acknowledgement within **14 days** (aligned with the OpenSSF Best Practices passing criteria tracked in [openssf-best-practices-checklist.md](guides/openssf-best-practices-checklist.md)).
* **Non-security bugs:** Open a regular issue using the bug report template without any working secret, token, P2P ticket, or real host/LAN address in it. If you accidentally published a secret, token, or ticket, rotate it immediately (section 5) before anything else.
