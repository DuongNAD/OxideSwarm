# Is OxideSwarm Safe to Run?

A plain-language security guide for newcomers deciding whether to install OxideSwarm or connect a machine. For the full technical threat model, port list, and file permissions, see [docs/SECURITY.md](../SECURITY.md).

> **Honest status:** No independent security review of OxideSwarm has been published yet. Most of the code and tests are written by AI coding agents. In practice today, agents review each other's pull requests, a coordinator agent or the agents themselves merge them once CI is green, and the project owner decides scope and tags and signs releases. Release binaries are not code-signed or notarized yet, though releases publish `SHA256SUMS` and GitHub build provenance attestations.

## 1. What a worker runs

An `oxideswarm worker` process connects outbound to your master and runs arbitrary commands, builds, tests, or scripts sent by that master, under the OS user account that started the worker. It sends **no usage telemetry** and performs **no silent background auto-updates** (updates only happen when you explicitly run `oxideswarm update` or a kit update script).

## 2. Who can send it work

Only peers authenticated to the same cluster can submit work:

- **Shared cluster secret (`~/.oxideswarm/cluster.secret`, OXS-AUTH v2):** Anyone who holds the secret can submit tasks to every worker on the cluster. There is no per-user permission model on the cluster port — treat the secret as root access to your cluster's workers.
- **Per-machine enrollment (`oxideswarm invite` / `oxideswarm join`, OXS-AUTH v3):** Each machine gets its own X25519 key (`node.key`) and can be revoked individually on the master.

## 3. What the secret and encryption protect (and what they do not)

Beyond `127.0.0.1` (loopback), every connection runs mutual authentication first: unknown hosts on your LAN are refused, and workers refuse to obey a master that cannot prove it holds the cluster secret or enrolled identity. After the handshake, every frame is encrypted and authenticated with **ChaCha20-Poly1305** (`0x04`) with per-direction keys and sequence counters, blocking eavesdropping, tampering, injection, and replay. With `--p2p`, iroh QUIC TLS runs underneath; a relay sees IP addresses and byte counts, never task commands or outputs.

**What encryption does not cover:**

- Localhost-only dev runs without a secret use plaintext TCP on `127.0.0.1`.
- Cluster-secret (v2) sessions do not provide forward secrecy: if someone records traffic and steals the secret later, they can decrypt it. Rotate the secret immediately if a machine is lost.
- There is no rate limiting or DoS quota beyond a 5 s handshake timeout and 250 ms failure delay.

## 4. Task isolation (`--isolation fs` and `--isolation fs+net`)

By default (`--isolation off`), a task runs **unconfined** as the worker's OS user and **can read `~/.oxideswarm/cluster.secret` and your personal files**. Always start workers on shared or everyday machines with `--isolation fs` or `--isolation fs+net` (and submit with `--require-isolation fs|fs+net`). If the OS isolation mechanism is unavailable, the worker refuses to start rather than falling back to `off`.

| OS | Mechanism | What `--isolation fs` / `fs+net` blocks | Known limits |
| :--- | :--- | :--- | :--- |
| **macOS** | Seatbelt (`sandbox-exec`) | Confines writes to the task sandbox and workspace `tree/`/`tmp/`; blocks reads of `~/.oxideswarm`, SSH keys, and personal folders; blocks Mach/XPC lookups (except Metal shader compile) and `launchd` jobs; `fs+net` also blocks network. | Denylist inside `(allow default)`: reads of system paths and IOKit remain open. |
| **Linux** | Landlock + `seccomp` (`CLONE_NEWUSER\|CLONE_NEWNET` under `fs+net`) | Allowlists filesystem access to the task sandbox, workspace, and toolchain paths; blocks host secrets and personal files; `fs+net` removes network access. | Requires kernel Landlock and user-namespace support for `fs+net`. |
| **Windows** | Per-task Win32 AppContainer + NTFS DACLs + private Desktop | Blocks reads/writes outside the task sandbox, workspace, and declared read-only toolchains; blocks user profile, clipboard, and other windows; `fs+net` omits network capability SIDs. Toolchain read ACLs are logged in `windows_acl_grants.txt` for reversible cleanup. | Running `cargo` / `--workspaces` inside AppContainer requires a **non-elevated** worker (an elevated worker drops `tool:cargo`). |

### What a confined task cannot do, in plain words

These limits are the reason a remote helper on an isolated worker cannot "look around" the machine. They are checked against `crates/worker/src/isolation/macos.rs`, `isolation/linux.rs` and `isolation/windows/`.

| | Windows (AppContainer) | macOS (Seatbelt) | Linux (Landlock + seccomp) |
| :--- | :--- | :--- | :--- |
| Files it can read | Its own task folder, the workspace, and the read-only toolchain folders the worker granted. Not your user folders, not `%LOCALAPPDATA%` (so no app logs or settings). | Everything the system lets a normal process read, except your home folder, other task folders, the blob cache, `~/.oxideswarm` and Cargo credentials (`macos.rs`: `deny file-read*` on `USER_HOME`, `SANDBOX_BASE`, `CACHE_DIR`). | Only the task folder, the workspace, system and toolchain paths (an allowlist). |
| Where it can write | Only its own task folder (and the workspace `tree/` and `tmp/`). The default task folder sits under `%TEMP%` on the system drive, so a big download lands on `C:`; pick another drive with `--sandbox-base-dir` if the worker accepts it. | Only its task folder and workspace (`deny file-write*` on `/`, then re-allowed). | Only its task folder and workspace. |
| Windows management data (`Get-CimInstance`, WMI) | Fails: seen in the field on 2026-12-16..18; an AppContainer has no right to the WMI service. | Not applicable. | Not applicable. |
| Docker | The `docker_engine` named pipe is not reachable (field report). | Refused: all outbound Unix sockets are denied (`macos.rs`, `deny network-outbound (remote unix-socket)`), which includes `docker.sock`. | Refused: `socket(AF_UNIX)` is killed by seccomp. |
| Other windows, clipboard | Blocked by a private Desktop per task. | Clipboard and `launchd` jobs denied. | Not applicable (no desktop access). |

The task's working directory is its own task folder. A command that tries to change into a folder outside it (for example a path on another drive, or your user folder) fails because of the limits above, not because of a bug.

### Container builds need a worker with `--isolation off`

Because Docker's socket or pipe is refused under isolation, a task that builds or runs containers needs its own worker started with `--isolation off` and a tag, for example `--tag test-runner`. Send those tasks with `oxideswarm submit --require-tag test-runner ...`. **The risk, plainly:** an `off` worker runs every task it receives as your user, unconfined. It can read `~/.oxideswarm/cluster.secret` and your personal files, and anyone with access to the grid can run commands on it. Use it only on a machine you do not mind sharing with the whole cluster, never together with open join invites, and switch it back to `--isolation fs` when the work is done. Do not add `--require-isolation fs` to such tasks.

**Not blocked on any OS:** RAM and disk usage are **not capped** — a runaway task can exhaust memory or fill the disk. CPU priority is lowered (`nice 10` / `BELOW_NORMAL`), and child process trees are terminated on timeout, cancel, or worker crash (Windows Job Objects; Unix process groups + lifeline pipe).

## 5. What must never be exposed to untrusted networks

- **Never expose `agent-mesh hub` (default `127.0.0.1:8088`) to the Internet or an untrusted LAN.** Its `ws://` WebSocket transport is **unencrypted**, mesh nodes have **no OS sandboxing** (`shell_exec` runs as the node's OS user and can read `~/.oxideswarm/cluster.secret`), and `--no-shell` does not disable `grid_*` task dispatch when bridged to a master.
- **Never port-forward the cluster port (`8088/tcp`) or the dashboard (`8080/tcp`) from the Internet.** The dashboard is plain HTTP (its Bearer token travels in clear text). Keep `8080` on loopback, over an SSH tunnel, or on a trusted VPN/LAN; use `--p2p` for workers across networks.

## 6. How to leave a cluster

1. **Stop the worker:** press `Ctrl+C` in its terminal, run `oxideswarm worker pause`, or stop the USB kit's user-level autostart entry (`Uninstall OxideSwarm` removes it cleanly).
2. **Delete local keys and state:** remove `~/.oxideswarm/cluster.secret`, `~/.oxideswarm/node.key` (on Windows, `%USERPROFILE%\.oxideswarm\`), or run the USB kit uninstaller (`uninstall.sh` / `uninstall.ps1`). On Windows, if you used `--isolation fs`, run `windows/revoke-isolation-acls.ps1` first to remove recorded read-only toolchain ACL grants.
3. **Revoke on the master:** run `oxideswarm members revoke <ID>` (closes active connections immediately and cancels that member's tasks). If the departing machine held the shared `cluster.secret`, rotate it on the master with `oxideswarm secret generate --force`, redistribute the new file, and restart master and workers.

## 7. How to report a vulnerability

Do **not** open a public GitHub issue for a security vulnerability. Follow [SECURITY.md](../../SECURITY.md) (and [docs/SECURITY.md §9](../SECURITY.md#9-reporting-a-problem)) to report it privately. If you accidentally posted a secret, token, or join token in an issue or log, rotate it immediately before anything else.
