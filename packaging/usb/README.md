# USB setup kit (kit format v1 and v0)

These scripts put OxideSwarm on a USB stick so a machine joins a cluster after one double-click
([design 0053](../../docs/design/0053-usb-setup-kit.md)).

- **Kit format v1 (recommended):** created by `oxideswarm usb create <DIR> --machines N` using an
  Argon2id + ChaCha20-Poly1305 encrypted invite (`invite.oxs`, [design 0051](../../docs/design/0051-machine-identity-and-invites.md)),
  a metadata manifest (`kit.json`), per-machine `node.key` identity, optional admin approval with
  pairing check digits, and instant revocation (`oxideswarm invite --revoke <invite_id>`). No
  cluster secret is written to the stick.
- **Kit format v0 (legacy):** created by `make_kit.sh` with a shared `join.token` ([design 0048](../../docs/design/0048-join-token.md)).

| File | What it does |
|---|---|
| `oxideswarm usb create` | Recommended CLI command (`crates/cli/src/usb_kit.rs`) writing `<DIR>/OxideSwarm/` v1 kits with `invite.oxs` and `kit.json` |
| `make_kit.sh` | Legacy v0 helper writing `<DIR>/OxideSwarm/`: these installers, the release archives for macOS (arm64 and x86_64), Windows and Linux with `SHA256SUMS`, and the join token read from standard input |
| `install.sh`, `Install OxideSwarm.command` | Install on Linux and macOS |
| `install.ps1`, `Install OxideSwarm.cmd` | Install on Windows |
| `Update OxideSwarm.command`, `Update OxideSwarm.cmd` | Update an install in place (`install.sh --update`, `install.ps1 -Update`) |
| `uninstall.sh`, `Uninstall OxideSwarm.command`, `uninstall.ps1`, `Uninstall OxideSwarm.cmd` | Remove what the installer added (on Windows, also revokes any `oxideswarm.toolchain` ACL grants recorded in `<folder>\home\windows_acl_grants.txt` via `revoke-isolation-acls.ps1` and removes `%TEMP%\oxideswarm-usb`) |
| `revoke-isolation-acls.ps1` | Copied from `windows/revoke-isolation-acls.ps1` so `uninstall.ps1` can revoke Windows isolation ACLs cleanly |
| `KIT_README.txt` | Becomes `README.txt` on the stick |

## Make a kit

On an admin machine with the stick mounted (for example `/Volumes/<STICK>` on macOS or `E:\` on
Windows):

```bash
oxideswarm usb create /Volumes/<STICK> --machines 4 --expires 7d --roles worker --archives <DIR>
# or download matching GitHub release archives directly:
oxideswarm usb create /Volumes/<STICK> --machines 4 --download
```

`oxideswarm usb create` generates a random 4-word passphrase (or reads one via `--passphrase-stdin`),
prints it once on the terminal, writes `invite.oxs` + `kit.json` (storing `version`, `machines`,
`roles`, `workspaces`, `gpu`, `require_approval`, and `invite_id`), and verifies every archive
against `SHA256SUMS` (and an optional online `SHA256SUMS` check). When passing `--archives <DIR>`,
`<DIR>` must contain `SHA256SUMS` and all four base platform archives
(`aarch64-apple-darwin.tar.gz`, `x86_64-apple-darwin.tar.gz`, `x86_64-pc-windows-msvc.zip`, and
`x86_64-unknown-linux-gnu.tar.gz`), plus all four `-gpu` archives when `--gpu` is set.

### Legacy v0 kit (`make_kit.sh`)

```bash
oxideswarm secret join-token --master <MASTER_IP>:8088 | bash packaging/usb/make_kit.sh /Volumes/<STICK> --version 0.4.11
```

`make_kit.sh` downloads the archives of that release from GitHub and checks them against
`SHA256SUMS`. `--archives <DIR>` takes them from a folder instead, and `--replace` replaces an
existing kit.

### Shared kit options (v1 `oxideswarm usb create` and legacy v0 `make_kit.sh`)

For a trial on someone else's machine, add `--no-autostart`. The kit then holds a `no-autostart`
file, and its installers add no start at login: the worker stops at logout or shutdown, and nothing
stays behind once the uninstaller has run. `--isolation off|fs` bakes a default worker isolation
mode into the kit (`isolation` file) so double-clicking `Install OxideSwarm.cmd` on Windows or
`Install OxideSwarm.command` on macOS uses that mode without command-line flags ([design 0055](../../docs/design/0055-usb-kit-windows-isolation.md)).

`--gpu` also puts the `-gpu` archives on the kit (built with `gpu-wgpu`, design 0053 D2). Only that
build can offer a GPU: the plain build never does, even on a machine with a graphics card. On a kit
with a GPU build, the installer asks `Let the cluster use this computer's GPU as well? [Y/n]` and
installs the GPU build on yes. Without a terminal to ask, it installs the plain build. `--gpu` and
`--no-gpu` (`-Gpu` and `-NoGpu` on Windows) answer the question in advance. The GPU build skips
software adapters, so on a machine without a GPU it behaves like the plain build.

### Bundled Windows developer tools (`make_kit.sh` only)

`--toolset full` (or a comma-separated subset of `python,rust,mingw,git`, currently supported by
`make_kit.sh`) bundles SHA-256-pinned
Windows developer tools from `packaging/usb/tools.lock` into `<DIR>/OxideSwarm/tools/` alongside
`tools/NOTICE.txt` (design 0110): Python embeddable (`python.org`), Rust `x86_64-pc-windows-gnu` at
the CI version (`1.96.0`), `w64devkit` MinGW-w64 GCC (`--tools-dir <DIR>` supplies local cached tool
archives instead of downloading them), and MinGit (`NOTICE.txt` links the exact GPL source
releases). On a toolset kit, `install.ps1` asks once whether to install the developer tools (default
Yes; `-Tools` and `-NoTools` skip the prompt), extracts them privately under `<folder>\tools\`, sets
`<folder>\cargo-home\` as `CARGO_HOME`, leaves `RUSTUP_HOME` unset, sets
`CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER` to Rust's self-contained linker inside
`start-worker.vbs` (so `PATH` and the Windows user environment never change), enables `--workspaces`
from the private `cargo`, grants `oxideswarm.toolchain` read/execute on `tools\` under `-Isolation
fs` (recorded in `home\windows_acl_grants.txt` for `uninstall.ps1`), and runs pinned end-to-end
checks (`python`, `rustc`, `RustCompilation`, `cargo build --release --offline` on `cc-check`, and
`git`). GNU builds of large OxideSwarm binaries use `--release` because debug DLLs hit Windows' GNU
export ordinal limit. `uninstall.ps1` removes `tools\` and `cargo-home\` along with the rest of
`<folder>`.

## Networks where machines cannot see each other

On school, office or café Wi-Fi, the machines often cannot reach each other directly (client
isolation). In that case, connect through iroh P2P instead of a LAN address:

1. Start the master with P2P. It needs outbound Internet access to the public relays:

   ```bash
   oxideswarm master --listen 0.0.0.0:8088 --p2p --p2p-ticket-file ~/.oxideswarm/master_ticket.txt
   ```

2. Make a v1 kit carrying the ticket (by default `oxideswarm usb create` already embeds the
   master's active P2P ticket when available, or pass `--p2p-ticket-file` explicitly):

   ```bash
   oxideswarm usb create /Volumes/<STICK> --machines 4 --p2p-ticket-file ~/.oxideswarm/master_ticket.txt --download
   ```

   Or for a legacy v0 kit (with no `--master`, the token holds only the ticket):

   ```bash
   oxideswarm secret join-token --p2p-ticket-file ~/.oxideswarm/master_ticket.txt | bash packaging/usb/make_kit.sh /Volumes/<STICK> --version 0.4.11
   ```

The installer saves the ticket, and the worker and the installer's checks connect through it, either
directly or through a relay. The master keeps the same ticket across restarts as long as
`master_key.bin` is kept. Check the network's rules before you run a cluster on it.

## Use it on a new machine

- **macOS:** double-click `Install OxideSwarm.command`.
- **Windows:** double-click `Install OxideSwarm.cmd` (when testing from a local folder on a non-removable drive such as `E:`, answer `N` to the final eject prompt; system `PATH` and `HKLM` registry are never touched — only per-user `HKCU:\Software\OxideSwarm\UsbKit` and optional per-user logon `Run` keys are written, and `Uninstall OxideSwarm.cmd` removes both).
- **Linux:** run `bash install.sh` in a terminal opened in the kit folder.

Each installer does the following, without administrator rights:
1. It checks the archive against `SHA256SUMS`, and on v1 kits also checks the online GitHub
   release `SHA256SUMS` over HTTPS when reachable (or against `OXIDESWARM_USB_ONLINE_SUMS_URL` if
   set to `https://...`, `file://...`, or `off`; plain `http://` is always refused).
2. It writes an install log to `<folder>/logs/install.log`, unpacks the binary into a per-user
   folder (`~/Library/Application Support/OxideSwarm`, `%LOCALAPPDATA%\OxideSwarm-USB`, or
   `~/.local/share/oxideswarm`), and automatically rolls back newly created files/registry entries if
   a fresh install fails (such as a wrong passphrase). Once the worker has been started, the rollback
   keeps `<folder>/logs` (`worker.log` and `install.log`, readable by the current user only), so the
   error can name a log that still exists; delete that folder when you no longer need it.
3. It joins the cluster and keeps the installed state in `<folder>/home` (through `OXIDESWARM_HOME`),
   so an existing `~/.oxideswarm` is never read or changed:
   - on **v1 kits**, it runs `oxideswarm join --invite-file invite.oxs --no-doctor` (prompting on an interactive TTY for the
     4-word passphrase and the `[y/N]` master-key fingerprint confirmation — `--invite-file` cannot be combined with `--confirm-on-stdin` — then waiting for
     admin approval via `oxideswarm members approve` unless the kit was created with `--no-approval`)
     and seeds `worker_id.<name>` from `cluster.secret` or `master_key` in `rusty-grid.toml` (when `oxideswarm doctor` runs afterward under OXS-AUTH v3 `node.key` enrollment without a shared `cluster.secret`, `PASS C1 Connect: connected without a cluster secret` is expected and confirms authenticated `node.key` connection);
   - on **legacy v0 kits**, it pipes `join.token` into `oxideswarm join` on standard input and seeds
     `worker_id.<name>` from `cluster.secret`.
4. When `kit.json` includes `worker` (or on legacy v0 kits), it starts the worker:
   - with the machine's name and `--no-portal`;
   - with `--max-concurrency` set to the logical processors of the performance cores, at most half
     of all processors and at least 1 (USB-4). Where the core types cannot be read, a machine with a
     battery gets a quarter of its processors. `--slots N` (`install.sh`) or `-Slots N`
     (`install.ps1`) sets the number; the installer prints the value it chose, and an update keeps
     a value set this way. Measured on 2026-11-10: an Intel Core i7-1355U laptop (2 performance
     cores) ran 2, 4 and 6 concurrent tasks at 2.9 s, 12.5 s and 39.6 s each, so it now gets 4
     slots instead of 6.
   - with `--workspaces` when `kit.json` enables `workspaces` (on v1, unless overridden by
     `--workspaces` / `--no-workspaces` / `-Workspaces` / `-NoWorkspaces`) or when `cargo` is on
     `PATH` (on legacy v0);
   - with `--isolation fs` on macOS and Linux (falling back to `off` only when `fs` was the default
     and the host kernel cannot start an isolated worker; an explicit `--isolation fs` or baked `fs`
     in the kit's `isolation` file fails instead of falling back), and `--isolation off` by default
     on Windows (or `-Isolation fs` / `make_kit.sh --isolation fs` when opted in; on Windows,
     `install.ps1` and `start-worker.vbs` set `OXIDESWARM_HOME=<folder>\home`,
     `RUSTY_GRID_ACL_GRANT_LOG=<folder>\home\windows_acl_grants.txt`, and
     `RUSTY_GRID_SANDBOX_BASE_DIR=<folder>\work` (`%TEMP%\oxideswarm-usb\sandboxes` only for an
     install in `%LOCALAPPDATA%` with `-Isolation fs`, see "Task folders on Windows" below), while
     `start-worker.vbs` also
     sets `HOME=<folder>\home` — so worker child processes read `HOME`-based git/ssh config from
     `<folder>\home` in both `off` and `fs` modes — and explicit `RUSTUP_HOME` / `CARGO_HOME` so
     `oxideswarm.toolchain` ACL grants are recorded in `<folder>\home\windows_acl_grants.txt` on
     release **0.1.1+** without touching `%USERPROFILE%\.oxideswarm`, and `uninstall.ps1` revokes
     them before deleting `<folder>` and `%TEMP%\oxideswarm-usb`.
     Note: release **0.1.1** predates `FEAT-3d` and `BUG-18`, so under `-Isolation fs` on `0.1.1`,
     `install.ps1` omits `--workspaces` and a bare `whoami` task resolves to `Git\usr\bin\whoami.exe`
     and exits `0xC0000142` unless invoked as `C:\Windows\System32\whoami.exe`; release **0.1.2+**
     supports `--workspaces` under `-Isolation fs` and resolves bare `whoami` to
     `%SystemRoot%\System32\whoami.exe`).
5. It waits until `oxideswarm workers --json` lists the worker as connected, at most 30 seconds, and
   checks every second that the worker still runs. When the worker stops (or is not listed in time),
   the installer prints the last 30 lines of `<folder>/logs/worker.log` under a header, then an error
   with the worker's exit code that names the log, which the rollback keeps.
6. When `kit.json` includes `worker` (or on legacy v0 kits), it adds a start at login: a LaunchAgent
   on macOS, a `systemd --user` unit (or `~/.config/autostart` XDG `.desktop` + `start-worker.sh`)
   on Linux, or an `HKCU` Run entry on Windows.
7. When `kit.json` includes `client` (or on legacy v0 kits), it runs `oxideswarm doctor` (skipped on
   worker-only v1 kits). On uninstall, `uninstall.sh --yes` runs non-interactively, and `--keep-key` / `-KeepKey` (or answering `y` at the prompt)
   retains `<folder>/home/node.key` so rejoining keeps the same machine identity.

`install.sh --no-autostart` and `install.ps1 -NoAutostart` skip the start at login, as does a
`no-autostart` file in the kit. `--isolation off|fs` (`-Isolation off|fs` on Windows) overrides the
default or baked `isolation` file. `--name` and `--install-root` (`-Name` and `-InstallRoot` on
Windows) change the defaults. Both `install.ps1` and `uninstall.ps1` declare `[CmdletBinding()]` so
unknown parameters fail immediately.

### One worker per machine

The installers write the worker's id file (`<folder>/home/worker_id.<name>`) before the first start,
so that uninstalling and installing again shows the same worker instead of a new one beside a
disconnected old entry. The id is a version 8 UUID made from a SHA-256 over the machine's own id
(`MachineGuid` on Windows, `IOPlatformUUID` on macOS, `/etc/machine-id` on Linux), the worker name
and the cluster secret: the machine id never leaves the machine, and the same machine gets unrelated
ids in different clusters. An existing id file is kept, and without a machine id the worker makes a
random one as before. Entries left by installs made before this change stay in the listing until
the master restarts. With per-machine keys and invites (ENROLL-1b), a reinstall that enrols a new
key keeps this id, which still belongs to the old member: ask the cluster owner to run
`oxideswarm members revoke <old member>` first.

### Remove the stick safely

After installing, updating or uninstalling, the `Install`, `Update` and `Uninstall` launchers ask
whether to eject the stick, and do it (`diskutil eject` on macOS, the Explorer *Eject* verb on
Windows). The installed worker does not run from the stick. Both launchers read their own file from
the stick, so the eject runs in a new shell after `cd /` on macOS, and on one already-parsed line on
Windows.

### Update a machine

Double-click `Update OxideSwarm.command` (macOS) or `Update OxideSwarm.cmd` (Windows), or run
`bash install.sh --update` on Linux, from a stick that carries a kit. The update:

- finds the install (`--install-root`, else on Windows the folder recorded in
  `HKCU\Software\OxideSwarm\UsbKit`, else `%LOCALAPPDATA%\OxideSwarm-USB` falling back to legacy `%LOCALAPPDATA%\OxideSwarm`) and stops if there is none;
- keeps its name, build (GPU or plain) and workspace choice from `kit-install.conf`
  (`kit-install.txt` on Windows), which the installer writes; for an older install the name comes
  from its `home/worker_id.<name>` file and, without a terminal, the plain build is kept;
- keeps the start at login as it is, and does not join again: the state in `<folder>/home` (cluster
  secret, worker id) stays;
- unless `--offline` (`-Offline` on Windows) or `OXIDESWARM_USB_ONLINE_UPDATE=off` is set (or an
  explicit `--gpu`/`--no-gpu` flavour switch is requested), first probes `oxideswarm update --check --json`
  over the network:
  - exit `0` (already up to date): keeps the running worker without downtime;
  - exit `10` (newer release available): stops the worker, runs `oxideswarm update --yes --no-restart`
    (verifying the ed25519 signature over `SHA256SUMS`, archive hash, and no downgrade), starts the
    worker again and waits until the master lists it;
  - exit `20` (offline/network error) or exit `2` (pre-0.4.9 binary without `update`): falls back to
    unpacking the stick's verified archive;
  - exit `21` (signature, checksum, downgrade, redirect, or size-cap verification failure): **fails
    closed with exit code `21`** and refuses to fall back to the stick archive. **Note for `0.4.9`
    installs:** `v0.4.9` shipped before the offline Ed25519 release signing key ceremony, so when a
    newer release (`0.4.10+`) is published, an online update check on `0.4.9` exits `10`, stops the
    worker, and then fails closed with exit `21` (`release signing public key is not yet configured`).
    Pass `-Offline` once on Windows (`powershell -ExecutionPolicy Bypass -File install.ps1 -Update -Offline`),
    `--offline` on macOS/Linux (`bash install.sh --update --offline`), or set
    `OXIDESWARM_USB_ONLINE_UPDATE=off` to install `0.4.10+` from the stick archive; subsequent
    updates from `0.4.10+` verify online signatures normally;
- when falling back to the stick, stops the worker (and its LaunchAgent or systemd unit), replaces
  the binaries after the same checksum check, starts it again and waits until the master lists it.
  It does not run the doctor.

An install that uses the GPU build is not updated from a kit without one, unless `--no-gpu`
(`-NoGpu`) asks for the plain build.

### Another drive on Windows

When the machine has another fixed NTFS or ReFS drive, `install.ps1` asks where to keep its files
and lists `%LOCALAPPDATA%\OxideSwarm-USB` (the default, always first) and `<drive>:\OxideSwarm-USB`
for each such drive, with the free space. A drive is offered only when the folder on it passes the
same check the install runs (no other account may rename or re-permission a folder on the way to it,
or delete or re-permission folders at the drive root); a drive that fails it is listed without a
number, as `not usable`, with the reason. Without a terminal to ask, it takes the default. `-InstallRoot <DIR>` names
the folder in advance (`-Update` still accepts legacy `%LOCALAPPDATA%\OxideSwarm` installs, while
fresh installs refuse `%LOCALAPPDATA%\OxideSwarm` and `%LOCALAPPDATA%\oxideswarm\workspaces` so they
never collide with a non-USB worker's default workspace root). A folder outside `%LOCALAPPDATA%`:

- must be on an internal fixed NTFS or ReFS drive (not USB/UASP, Thunderbolt/external, FireWire, SD, MMC, or file-backed virtual), not on the kit's drive, not the root of a drive, and new,
  empty or an earlier install of the kit. FAT and exFAT keep no permissions, and a removable or external
  drive can be pulled out while a task runs;
- gets a protected DACL the installer builds itself: full control for the current user, `SYSTEM` and
  `Administrators` only, owned by the current user. A new folder is created with it in one call; an
  existing one must belong to the current user and hold nothing another account owns or has rights
  on, and no folder on the way to it may be renamed, deleted or re-permissioned by another account.
  The result is checked before anything is written, for an update too. A new folder at the root of
  a data drive otherwise lets every local account change its content;
- also holds the task folders and the file cache (`RUSTY_GRID_SANDBOX_BASE_DIR=<folder>\work`), as
  an install under `%LOCALAPPDATA%` does (see "Task folders on Windows").
  In both locations, whenever `--workspaces` is enabled, `install.ps1` always passes
  `--workspace-root <folder>\workspaces` (or `<folder>\usb-kit\workspaces` when updating a legacy
  `%LOCALAPPDATA%\OxideSwarm` install) and marks it with `.oxideswarm-usb-workspaces`.

The installer records the folder in `HKCU\Software\OxideSwarm\UsbKit`, and `uninstall.ps1` removes
that install when it gets no `-InstallRoot` (falling back to `%LOCALAPPDATA%\OxideSwarm-USB`, then
legacy `%LOCALAPPDATA%\OxideSwarm`). Before stopping or deleting anything, `uninstall.ps1` refuses to
remove `$InstallRoot` if `$InstallRoot\workspaces` lacks `.oxideswarm-usb-workspaces` or is used by
another worker or service, naming which worker uses it. An install from a kit older than that marker
is still removed when the install folder carries the installer's own `.oxideswarm-usb-install`
marker, `workspaces` is a real folder with no link inside, no running worker or service uses it, and
it is not `%LOCALAPPDATA%\oxideswarm\workspaces` (the default workspace root of a non-USB worker).
While an install exists in one folder, the installer refuses another one unless `-InstallRoot` asks
for it.

### Task folders on Windows

The worker keeps its task folders and file cache (its sandbox base) in `<folder>\work`, wherever the
install folder is. The one exception is an install under `%LOCALAPPDATA%` with `-Isolation fs`: the
isolated worker accepts no other folder inside the user profile than one under `%TEMP%`, so that
install uses `%TEMP%\oxideswarm-usb\sandboxes`, which `uninstall.ps1` removes. Installs made before
2026-11-18 used `%TEMP%\oxideswarm-usb\sandboxes` for every install under `%LOCALAPPDATA%`; an update
keeps the folder an install already uses unless the worker can no longer use it.

Before it joins, the installer checks that folder the way the worker will: no other account may
rename, delete or re-permission a folder on the way to it, delete or re-permission folders at the
drive root, or write in the folder itself. When the check fails, it stops with, for example, `your
Temp folder (C:\Users\<you>\AppData\Local\Temp) lets these accounts change it: ...`, and prints the
`icacls "<folder>" /remove:g "*<SID>" ...` command (or `icacls "<folder>" /reset` when explicit
grants belong to unresolvable SIDs) that removes those grants. It never runs that
command: changing the permissions of your folders is your decision.

The checks in steps 5 and 7 run with `RUST_LOG=off`, because release 0.1.x writes informational
logs to standard output. On Windows PowerShell 5.1, `install.ps1` escapes the double quotes of a P2P
ticket before it passes the ticket to `oxideswarm`, because PowerShell 5.1 drops them.

## Security

- **Legacy v0 join tokens carry the cluster secret.** Anyone holding a v0 stick can join the cluster
  and run work on its workers. Keep the stick with people you trust. If a v0 stick is lost, change
  the cluster secret (`docs/SECURITY.md` section 5).
- **Checksums catch damage, and online `SHA256SUMS` catches tampered release archives.** Stick
  checksums detect corrupted copies, and online `SHA256SUMS` comparison catches mismatched archives
  over HTTPS/file (while plain `http://` is refused). Always confirm the master fingerprint and
  pairing check digits during `join` so an offline stick swap cannot redirect you to an unknown master.
- **v1 invite kits isolate risk.** Each v1 kit uses an Argon2id + ChaCha20-Poly1305 encrypted
  `invite.oxs` capped at N machines and expiry; revoke a lost stick immediately with
  `oxideswarm invite --revoke <invite_id>` (see `kit.json`). On legacy v0 kits, rotate `cluster.secret`.
- **Joining gives the cluster code execution.** Only join clusters of people you trust.

## Tests

`cargo test --locked --test cli_usb_kit_e2e` tests end-to-end `usb create` + `join --invite-file` +
approval + expiry/use-cap + revocation + privacy. `python3 tests/test_launcher_scripts.py` tests
`make_kit.sh`, `install.sh`, `uninstall.sh`, `install.ps1`, and `uninstall.ps1` (v0 and v1 flows).
The scripts were run by hand from a stick on Windows 11 on 2026-11-09: `install.ps1` joined the worker, and `uninstall.ps1` stopped it.
On 2026-11-10, a P2P-only trial kit made with `--no-autostart` passed under Windows PowerShell 5.1
through `Install OxideSwarm.cmd` with no manual change, and from a stick on macOS.
