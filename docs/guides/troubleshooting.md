# Troubleshoot first-run problems

## Goal

Diagnose and fix common first-run problems on an OxideSwarm `v0.4.10` cluster across macOS, Windows, and Linux, then verify the cluster is healthy with `oxideswarm doctor`.

## Prerequisites

- OxideSwarm `v0.4.10` installed (`oxideswarm --version` prints `rusty-grid 0.4.10`).
- Access to the terminal output of the master, worker, or client that failed.
- For port, flag, and environment variable definitions, see [docs/reference.md](../reference.md). For the threat model and private file permissions, see [docs/SECURITY.md](../SECURITY.md).

## Steps

Start every diagnosis with two read-only checks.

On the client or master machine:

```bash
oxideswarm --version
oxideswarm doctor --master <MASTER_IP>:8088
```

On the worker machine (if the worker is running locally):

```bash
oxideswarm worker status
```

Use the first failing check (`C1`..`C8`) or error message to jump to the matching section below.

### 1. Worker or client times out or is refused connecting to the master

**Observed `v0.4.10` output:**

```text
  FAIL  C1 Connection   Connection failed: Failed to connect to Master at <MASTER_IP>:8088: No connection could be made because the target machine actively refused it.
```

On a LAN where a firewall drops packets silently, the command hangs until timeout even when `ping <MASTER_IP>` succeeds.

**Cause:**

- The master was started with the default loopback listener (`127.0.0.1:8088`) instead of `--listen 0.0.0.0:8088`.
- The host firewall blocks inbound TCP `8088` (on Windows, verify the network profile is **Private** rather than **Public** and that an inbound rule allows TCP `8088` on the local subnet only; never expose `8088` to the public Internet).
- The machines are on different networks and `--p2p` was not enabled on the master.

**Fix:**

1. On the master machine, confirm `--listen 0.0.0.0:8088` (or `--p2p` across networks) is active.
2. On the master host firewall, allow inbound TCP `8088` for the local subnet only (or switch to `--p2p`, which needs no inbound port).
3. Re-run `oxideswarm doctor --master <MASTER_IP>:8088` from the client.

### 2. Stale `p2p_ticket` or skipped working-directory `rusty-grid.toml`

**Observed `v0.4.10` output:**

```text
ERROR rusty_grid_worker::client: The configured P2P ticket cannot be used; fix --p2p-ticket (copy it again from the Master) ... error=Configuration error: Invalid P2P ticket: ...
```

Or when a `rusty-grid.toml` exists in the current directory (`SEC-10`, [design 0070](../design/0070-no-working-directory-config.md)):

```text
Skipping config file ./rusty-grid.toml in the working directory (pass --config <PATH> or RUSTY_GRID_CONFIG to load it).
```

**Cause:**

- `~/.oxideswarm/rusty-grid.toml` (`%USERPROFILE%\.oxideswarm\rusty-grid.toml` on Windows) contains an old `p2p_ticket` or `master` entry from an earlier session, so the CLI dials that ticket instead of the current LAN master.
- OxideSwarm ignores `./rusty-grid.toml` in the working directory by default for safety.

**Fix:**

1. Open `<OXIDESWARM_HOME>/rusty-grid.toml` (default `~/.oxideswarm/rusty-grid.toml`) and remove any stale `p2p_ticket` line, or start a clean profile by setting `OXIDESWARM_HOME` to a fresh directory.
2. To load a project-local config file intentionally, pass `--config <PATH>` or set `RUSTY_GRID_CONFIG=<PATH>`.

### 3. Authentication refused (`exit 6`), secret mismatch, or `--auth members` lockout

**Observed `v0.4.10` output:**

```text
Authentication required: refusing to connect to the master at 192.0.2.1:8088 without a cluster secret: the command, environment and input of your tasks would go to whichever host answers. Provide the secret (--secret-file PATH, OXIDESWARM_SECRET=<secret>, or copy ~/.oxideswarm/cluster.secret from the master machine), or pass --insecure to continue without authentication (not recommended)
```

Running `oxideswarm invite` against a fresh master started with `--auth members` before enrolling an admin key also exits with code `6` (`Authentication required: master requires the cluster secret`).

**Cause:**

- Two machines each started a master and generated different `cluster.secret` files (split-brain cluster).
- The worker or client has neither `cluster.secret` nor an enrolled `node.key`.
- The master was started with `--auth members` before any admin member was enrolled, locking out local `cluster.secret` administration.

**Fix:**

1. Run only one master in the cluster. Enrol every other machine with `oxideswarm invite --code` / `oxideswarm join --code` ([add-a-machine.md](add-a-machine.md)) or copy the master's single `cluster.secret` over a trusted channel (never via chat, email, or a synced folder).
2. Keep the default `--auth both` when bootstrapping a fresh master so the local `cluster.secret` can issue invites and approve or revoke members; switch to `--auth members` only after an admin key is enrolled.

### 4. Windows wide-ACL warnings or refused directory on exFAT / shared drive

**Observed `v0.4.10` output:**

```text
WARN rusty_grid_master::server::members: members directory '<PATH>' is accessible by other accounts (...); to make it private run: icacls "<PATH>" /inheritance:r /grant:r ...
```

Starting `oxideswarm master --state-dir` or `oxideswarm worker --sandbox-base-dir` on an exFAT/FAT32 volume or an NTFS drive whose root grants write access to `Users` or `Authenticated Users` fails closed at startup (`BUG-24`, [design 0085](../design/0085-state-dir-without-permissions.md); [design 0021](../design/0021-private-default-sandbox-base.md)).

**Cause:**

- Files copied manually onto Windows inherit wide directory ACLs.
- exFAT and FAT32 do not store NTFS ACLs, and secondary NTFS drives often inherit `Authenticated Users:(OI)(CI)(M)` or `(F)`.

**Fix:**

1. Keep `OXIDESWARM_HOME`, `--state-dir`, and `--sandbox-base-dir` in a private folder on an NTFS drive (for example `%LOCALAPPDATA%\OxideSwarm` on Windows).
2. On Windows, tighten permissions on copied secret files or state directories using the exact `icacls` command printed in the warning, or:

On the Windows machine:

```powershell
icacls "%USERPROFILE%\.oxideswarm\cluster.secret" /inheritance:r /grant:r "%USERNAME%:F" SYSTEM:F Administrators:F
```

### 5. macOS Gatekeeper quarantine block or Windows SmartScreen prompt

**Symptom:**

- macOS refuses to run a browser-downloaded binary ("cannot be opened because the developer cannot be verified").
- Windows SmartScreen prompts before running `oxideswarm.exe` or a USB kit `.cmd` script.

**Cause:**

- Release archives are not yet code-signed or notarized (`ECO-5`, Planned). macOS sets `com.apple.quarantine` on browser downloads (binaries fetched by `scripts/install.sh` or `curl` carry no quarantine attribute).

**Fix:**

1. Always verify `SHA256SUMS` (and `gh attestation verify` when `gh` is installed) before running the binary ([README.md](../../README.md#install)).
2. On macOS, install with `scripts/install.sh` or clear the browser quarantine attribute on the unpacked folder:

On the macOS machine:

```bash
xattr -dr com.apple.quarantine oxideswarm-0.4.10-aarch64-apple-darwin
```

3. On Windows, confirm the `Get-FileHash` SHA-256 matches `SHA256SUMS`, then unblock the browser-downloaded `.zip` before extracting (`Unblock-File -Path .\oxideswarm-0.4.10-x86_64-pc-windows-msvc.zip`) or choose **More info -> Run anyway** in SmartScreen.

### 6. Windows `--isolation fs` (AppContainer) failures: Administrator shell, MSYS2 `sh.exe`, or ACL cleanup

**Symptom:**

- An elevated (Administrator) Windows worker logs a warning and drops `tool:cargo`, or refuses to run isolated tasks (`SEC-11`, [design 0078](../design/0078-no-elevated-token-fallback.md)).
- A task running an MSYS2 binary such as `Git\usr\bin\sh.exe` fails inside `--isolation fs`.
- After uninstalling or finishing a trial, temporary toolchain ACL entries (`oxideswarm.toolchain`) remain on disk.

**Cause:**

- Windows cannot run `cargo` or isolated AppContainer tasks reliably from an elevated token ([design 0033](../design/0033-os-level-task-isolation.md) D4).
- `msys-2.0.dll` cannot initialize inside a Windows AppContainer (`BUG-18`, [design 0055](../design/0055-usb-kit-windows-isolation.md)).
- `--isolation fs` records its reversible read+execute toolchain grants in `<OXIDESWARM_HOME>/windows_acl_grants.txt`.

**Fix:**

1. Start `oxideswarm worker --isolation fs` from a normal (non-elevated) Windows terminal.
2. Inside isolated Windows tasks, call native executables (`cmd /C`, `powershell`, `python`, `cargo`) rather than MSYS2 `Git\usr\bin` tools.
3. On first start of `oxideswarm worker --isolation fs` on a Windows developer machine with large Rustup/Visual Studio trees, initial AppContainer toolchain ACL setup can take up to ~1 minute before the worker connects (if `oxideswarm doctor` shows `0 connected` immediately, wait a moment and re-run). If you pass a custom `--sandbox-base-dir`, include `sandbox` in the folder name (for example `E:\oxideswarm-sandbox`) so `revoke-isolation-acls.ps1` restores its SDDL cleanly without warning.
4. Before deleting `OXIDESWARM_HOME` on Windows, revoke the temporary toolchain grants:

On the Windows worker machine:

```powershell
powershell -ExecutionPolicy Bypass -File .\windows\revoke-isolation-acls.ps1
```

(USB setup kit users can run `Uninstall OxideSwarm.cmd` from the kit folder.)

### 7. Short-code pairing (`invite --code` / `join --code`) times out or token argument is rejected

**Observed `v0.4.10` output:**

```text
A join token must not be given as an argument: it would stay in your shell history and be visible in the process list. Pipe it in instead, for example `pbpaste | oxideswarm join`, or `ssh master oxideswarm secret join-token | oxideswarm join`.
```

With `invite --code` / `join --code`, pairing either times out waiting for UDP `8087` discovery or exits immediately after one mistyped code.

**Cause:**

- `oxideswarm join` accepts tokens and invites on `stdin` only so they stay out of shell history and process lists ([design 0048](../design/0048-join-token.md)).
- Wi-Fi client isolation or a firewall can drop UDP `8087` discovery broadcasts.
- SPAKE2 short-code pairing enforces a single-guess burn rule ([design 0052](../design/0052-short-code-pairing.md)): one wrong code burns the invite immediately.

**Fix:**

1. Always pipe join tokens or `oxs1-invite:...` strings on `stdin` (never pass them as a positional argument).
2. If UDP `8087` discovery does not find the inviter on the LAN, pass `--pair-host <MASTER_IP>:<PAIR_PORT>` to `oxideswarm join --code`, or fall back to `oxideswarm invite` and pipe `oxs1-invite:...` on `stdin`.
3. If the spoken code was mistyped, generate a fresh `oxideswarm invite --code` on the master and retry.

### 8. USB kit `invite.oxs` passphrase mismatch or `members revoke` rejects `<PENDING_ID>`

**Observed `v0.4.10` output:**

```text
Error: Configuration error: no member matching '<PENDING_ID>'
```

Passing the wrong passphrase to `oxideswarm join --invite-file invite.oxs` exits with code `1` without writing `node.key` or `rusty-grid.toml`.

**Cause:**

- Encrypted USB kit invites fail closed on passphrase mismatch.
- `oxideswarm members approve <PENDING_ID> --code <NNNNNN>` creates an enrolled member whose `<MEMBER_ID>` differs from the earlier `<PENDING_ID>` shown by `oxideswarm members pending`.

**Fix:**

1. For a mistyped USB kit passphrase, re-run `oxideswarm join --invite-file <PATH>` from an interactive terminal (TTY required for the `[y/N]` master-key fingerprint confirmation; `--invite-file` cannot be combined with `--confirm-on-stdin`) with the exact passphrase; no partial config files were written.
2. Before revoking a member, list enrolled members and pass the approved `<MEMBER_ID>`:

On the master machine:

```bash
oxideswarm members list --master 127.0.0.1:8088
oxideswarm members revoke <MEMBER_ID> --master 127.0.0.1:8088
```

### 9. Tasks stay `Queued` (no matching worker, paused worker, or limits)

**Observed `v0.4.10` output:**

```text
  PASS  C1 Connect                                 connected and authenticated in 2 ms
  FAIL  C2 Workers                                 0 connected, at least 1 expected
```

Even with a worker connected, `oxideswarm submit --wait` waits until timeout if no connected worker matches `--os`, `--require-tool`, `--require-tag`, `--require-isolation`, or `--vram-mb`, or if the worker is paused or outside its contributor limits (`NET-9`). Note that `--fail-unfulfillable-tasks` fails tasks immediately only when at least one worker is registered and none can satisfy the requirements; when zero workers are connected, tasks stay queued until a worker connects.

**Cause:**

- No worker is connected, or the connected worker lacks a required tag (for example `iso:fs`, `tool:cargo`, or a user `--tag`).
- The worker is paused (`oxideswarm worker pause`) or held back by CPU, schedule, daily-budget, metered-network, or battery limits ([contributor-controls.md](contributor-controls.md)).
- On an elevated Windows worker, `tool:cargo` is dropped automatically (see item 6).

**Fix:**

1. On the client or master, run `oxideswarm workers` to verify the worker is online and check its advertised tags.
2. On the worker machine, run `oxideswarm worker status` to check pause state and active limits; run `oxideswarm worker resume` if paused.
3. While debugging placement filters, start the master with `--fail-unfulfillable-tasks` so unsatisfied requirements fail fast with the missing tag.

### 10. Mixed-version handshake refusal or `oxideswarm update` verification failure

**Symptom:**

- A peer fails to connect after a partial upgrade with `unsupported protocol version` or `unsupported auth version`.
- `oxideswarm update` refuses to apply a downloaded release with a signature or checksum verification error.

**Cause:**

- OxideSwarm supports a one-version protocol compatibility window with the **master upgraded first** ([design 0083](../design/0083-one-version-window.md)); upgrading a worker ahead of the master or skipping across incompatible auth versions is refused.
- `oxideswarm update` verifies `SHA256SUMS.sig` against the embedded Ed25519 signing public key and checks the archive SHA-256 before unpacking; any tampered or mismatched file fails closed ([design 0118](../design/0118-remote-update.md)).

**Fix:**

1. Check every machine with `oxideswarm --version`, upgrade the **master first**, then upgrade workers and clients ([cut-a-release.md](cut-a-release.md)).
2. If `oxideswarm update` fails signature or checksum verification, stop and check the download URL or network path; never bypass checksum or signature checks.

### 11. Tasks under `--isolation fs` cannot access user folders, WMI, or Docker (`FLD-1`)

**Symptom:**

- Under `--isolation fs`, a task fails with `Access is denied` or `Operation not permitted` when reading user folders, `%LOCALAPPDATA%`, or Windows CIM/WMI (`Get-CimInstance`), or writes large temporary files onto `C:` instead of another drive.
- Container commands (`docker build`, `docker ps`) fail to reach the Docker daemon (`docker.sock` on macOS/Linux or `//./pipe/docker_engine` on Windows) inside an isolated task.

**Cause:**

- By design, `--isolation fs` restricts filesystem reads and writes to the task sandbox, the active workspace, and explicitly allowed read-only toolchains ([is-it-safe.md](is-it-safe.md)). Windows AppContainer tokens have no access to `%LOCALAPPDATA%` or WMI, default sandboxes live under `%TEMP%`, and container daemon sockets/named pipes are blocked so a confined task cannot escape through Docker.

**Fix:**

1. To expose a narrow read-only runtime (such as a specific Python or SDK version folder), restart the worker with `--isolation-read-dir <DIR>` ([docs/reference.md](../reference.md#oxideswarm-worker-flags)); broad home folders and credential paths are refused. To move Windows sandboxes off `C:`, pass `--sandbox-base-dir <PRIVATE_DIR>` on another private NTFS drive.
2. For container builds that need the Docker daemon, start a separate worker on an owner-trusted machine with `--isolation off --tag test-runner` (or another tag) and route only those jobs with `oxideswarm submit --require-tag test-runner`. Tasks on an `--isolation off` worker run unconfined as that OS user and can read personal files and `~/.oxideswarm/cluster.secret` ([is-it-safe.md](is-it-safe.md)).

### 12. Multi-line scripts submitted from PowerShell 5.1 or `cmd.exe` arrive truncated or misquoted (`FLD-2`)

**Symptom:**

- A multi-line script passed inline after `--command bash -- -lc "..."` or `-- powershell -Command "..."` from Windows PowerShell 5.1 or `cmd.exe` arrives truncated or fails with quoting/syntax errors on the worker.

**Cause:**

- Windows PowerShell 5.1 and `cmd.exe` mangle quotes and split newlines when invoking native binaries before `oxideswarm.exe` receives the arguments. In addition, `--script-file` is accepted only for `--type shell` tasks (passing it with `--command` is refused).

**Fix:**

1. Save the script to a local file (up to `32 MiB`) and submit it as a shell task with `--type shell --script-file <FILE>` (adding `--interpreter <PROG>` for `bash`, `python3`, or `powershell`):

On the client machine:

```powershell
oxideswarm submit --type shell --os macos --interpreter bash --script-file .\job.sh --wait
oxideswarm submit --type shell --os windows --interpreter powershell --script-file .\job.ps1 --wait
```

2. For short one-liners targeting Windows `powershell`, pass base64-encoded UTF-16LE via `-EncodedCommand`. To feed a local file to a command's standard input instead of executing it as a script, use `--stdin-file <FILE>`.

### 13. Master dashboard fails to bind `127.0.0.1:8080` on Windows (`os error 10013`) (`FLD-6`)

**Observed `v0.4.11` output:**

```text
WARN rusty_grid_master::server: Web UI port binding failed; continuing master RPC without Web UI error=An attempt was made to access a socket in a way forbidden by its access permissions. (os error 10013) addr=127.0.0.1:8080
```

**Cause:**

- Windows Hyper-V, WSL2, or WinNAT excluded port ranges frequently reserve TCP `8080` (`WSAEACCES` / `os error 10013`), or another local program is already listening on `127.0.0.1:8080`. Master RPC on port `8088` continues running without the dashboard; OxideSwarm does not silently switch dashboard ports.

**Fix:**

1. Start the master with a free loopback dashboard port using `--dashboard-port <FREE_PORT>` (or `--web-ui-addr 127.0.0.1:<FREE_PORT>`):

On the Windows master machine:

```powershell
oxideswarm master --dashboard-port 18080
```

2. To inspect Windows excluded TCP port ranges (read-only), run `netsh interface ipv4 show excludedportrange protocol=tcp`.

### 14. macOS USB kit `.command` or `.sh` files lose execute permissions after repacking on Windows (`FLD-7`)

**Symptom:**

- Double-clicking a macOS `.command` launcher or running a `.sh` script from a kit folder copied via a `.zip` archive fails with `Permission denied` or *"you do not have appropriate access privileges"*.

**Cause:**

- OxideSwarm's own kit builders (`oxideswarm usb create` and `packaging/usb/make_kit.sh`) set Unix mode `0755` on `.sh` and `.command` files directly. Repacking a kit folder into a `.zip` on Windows with PowerShell `Compress-Archive` strips Unix execute bits from zip entries.

**Fix:**

1. Build or distribute kits directly with `oxideswarm usb create` ([packaging/usb/README.md](../../packaging/usb/README.md)) or pack archives with a Unix-mode-preserving tool (for example Python `zipfile` setting `0o755 << 16` external attributes, or `zip`/`tar` on macOS/Linux).
2. On macOS, restore execute permissions on an already-unpacked kit directory:

On the macOS machine:

```bash
chmod +x *.command *.sh
```

### 15. `pip install` or TLS verification fails inside macOS `--isolation fs` (`OSStatus -26276`) (`FLD-8`)

**Symptom:**

- Inside a macOS `--isolation fs` or `fs+net` task on `v0.4.11`, `pip install` (Python `pip` 25+, which defaults to `truststore`) or `security verify-cert` fails TLS certificate verification (`OSStatus -26276`).

**Cause:**

- macOS `SecTrustEvaluate` queries the per-user Mach service `com.apple.trustd.agent` to validate system certificate chains. In `v0.4.11`, the Seatbelt profile denied that lookup (`FLD-8` adds `com.apple.trustd.agent` while keeping `com.apple.SecurityServer` and `~/Library/Keychains` denied).

**Fix:**

1. Upgrade the macOS worker to a release containing `FLD-8` (`com.apple.trustd.agent` allowed in `crates/worker/src/isolation/macos.rs`) so `pip install` works under `--isolation fs` without extra flags.
2. On `v0.4.11` macOS workers as a temporary workaround, pass `--use-deprecated=legacy-certs` to `pip` so it uses bundled `certifi` certificates instead of macOS `truststore`.

## Verify

On the client or master machine, run `oxideswarm doctor` and a short waited task after applying the fix:

```bash
oxideswarm doctor --master <MASTER_IP>:8088
oxideswarm submit --master <MASTER_IP>:8088 --wait -- hostname
```

Expected `v0.4.10` output when the master and at least one worker are healthy:

```text
OxideSwarm doctor: master <MASTER_IP>:8088

Checks
  PASS  C1 Connect                                 connected and authenticated in <N> ms
  PASS  C2 Workers                                 1 connected
  ...
Summary: <N> passed, 0 warnings, 0 failed, <S> skipped
```

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `C1` fails with connection refused or timeout | Master bound to `127.0.0.1`, firewall blocks TCP `8088`, or different networks without `--p2p` | Use `--listen 0.0.0.0:8088`, allow LAN TCP `8088`, or use `--p2p` |
| `Invalid P2P ticket` or `./rusty-grid.toml` skipped | Stale `p2p_ticket` in `<OXIDESWARM_HOME>/rusty-grid.toml`; working-directory config ignored by default | Remove stale `p2p_ticket` or isolate `OXIDESWARM_HOME`; pass `--config <PATH>` explicitly |
| Exit `6` (`Authentication required`) | Missing or mismatched `cluster.secret`, or `--auth members` set before enrolling an admin key | Run one master, enrol via `invite`/`join`, keep default `--auth both` while bootstrapping |
| Wide-ACL warning or refused `--state-dir` / sandbox | Copied secret file inherited wide ACLs, or path is on exFAT/shared drive | Move state to a private NTFS folder and run the printed `icacls` command |
| Gatekeeper or SmartScreen blocks binary | Unsigned release archive (`ECO-5` Planned); macOS browser quarantine flag | Verify `SHA256SUMS` first, then run `xattr -dr com.apple.quarantine` (or use `scripts/install.sh`) |
| Windows `--isolation fs` drops `tool:cargo` or fails `sh.exe` | Elevated terminal or MSYS2 binary inside AppContainer | Run worker non-elevated, use native Windows tools, revoke ACLs with `windows/revoke-isolation-acls.ps1` |
| `join` rejects token arg or pairing burns | Token passed as CLI argument, UDP `8087` blocked, or mistyped spoken code | Pipe token on `stdin`, pass `--pair-host <MASTER_IP>:<PAIR_PORT>`, or mint a new `invite --code` |
| `no member matching` on `revoke` or kit passphrase fails | Passed `<PENDING_ID>` instead of approved `<MEMBER_ID>`, or wrong kit passphrase | Run `oxideswarm members list` for `<MEMBER_ID>`; re-run `join --invite-file` with exact passphrase |
| Tasks remain `Queued` | `0` workers, missing tag (`iso:fs`, `tool:cargo`), or worker paused / limited | Check `oxideswarm workers` and `oxideswarm worker status`; resume or adjust limits |
| `unsupported protocol version` or `update` signature error | Worker upgraded ahead of master, or tampered/mismatched release file | Upgrade master first; never bypass `SHA256SUMS.sig` verification |
| `--isolation fs` blocks user folders, WMI, or Docker | Sandbox confines reads/writes and blocks container daemon sockets by design (`FLD-1`) | Use `--isolation-read-dir` for narrow runtimes or a separate tagged `--isolation off` worker for Docker |
| Multi-line script truncated from PowerShell 5.1 / `cmd.exe` | Shell argument quoting strips quotes/newlines before `oxideswarm.exe` (`FLD-2`) | Use `oxideswarm submit --type shell --script-file <FILE>` (or `-EncodedCommand` for Windows PowerShell) |
| Dashboard bind fails on Windows `127.0.0.1:8080` (`os error 10013`) | Port `8080` is in a Windows excluded range or already in use (`FLD-6`) | Restart master with `--dashboard-port <FREE_PORT>` (or `--web-ui-addr 127.0.0.1:<FREE_PORT>`) |
| macOS kit `.command`/`.sh` loses execute bit (`Permission denied`) | Repacking a kit with Windows `Compress-Archive` drops Unix mode `0755` (`FLD-7`) | Use `oxideswarm usb create` / mode-preserving `zipfile`, or run `chmod +x *.command *.sh` on macOS |
| `pip install` TLS fails in macOS `--isolation fs` (`OSStatus -26276`) | `v0.4.11` Seatbelt profile blocks Mach lookup `com.apple.trustd.agent` (`FLD-8`) | Upgrade worker past `FLD-8`, or pass `--use-deprecated=legacy-certs` to `pip` on `v0.4.11` |
