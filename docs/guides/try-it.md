# Try OxideSwarm on Your Own Machines

> **Safety rules — read first ([Is OxideSwarm safe to run?](is-it-safe.md))**
> - Run OxideSwarm **only on machines you own**.
> - **Never join a cluster operated by someone you do not know** — a worker runs arbitrary commands sent by its master.
> - Always start workers with **`--isolation fs`** (task sandbox) on everyday machines.
> - **Never use `--insecure` off loopback** (`127.0.0.1`).
> - **Never expose the `agent-mesh hub`** (unencrypted `ws://`, no OS sandbox) to a LAN or the Internet.

## Who this is for

Anyone with **two or more machines you own** (Windows, macOS, or Linux) who wants to test offloading builds, tests, or scripts from one machine to another on your own network. Release binaries are not code-signed yet and no independent security audit has been published ([is-it-safe.md](is-it-safe.md)).

## Follow a short path

Start from the [GitHub Releases page](https://github.com/DuongNAD/OxideSwarm/releases/latest) and note the time when you begin (for question 1 below):

- **Rust `cargo test` offload (recommended, 8 steps):** follow [Offload cargo test to another machine](offload-cargo-test.md).
- **General two-machine smoke test (no Rust project needed, 6 steps):** follow [Run a macOS machine and a Windows machine as one cluster](two-machine-cluster.md).

## SmartScreen and Gatekeeper prompts (unsigned binaries)

Because release archives are not code-signed or notarized yet, your OS may warn if you download them with a web browser:

- **Windows:** Defender SmartScreen shows **"Windows protected your PC"** on a browser-downloaded `.zip` extracted via File Explorer, or PowerShell blocks a browser-downloaded `.ps1`.
- **macOS:** Gatekeeper shows **`"oxideswarm" Not Opened`** / **"developer cannot be verified"** on a browser-downloaded archive.

Using the one-line installers (`scripts/install.ps1` via `Invoke-WebRequest` on Windows; `scripts/install.sh` via `curl` on macOS) avoids Mark-of-the-Web and quarantine flags. Always verify `SHA256SUMS` first; full step-by-step commands (`Unblock-File`, `xattr -dr com.apple.quarantine`, and GUI steps) are in [Troubleshooting §5](troubleshooting.md#5-macos-gatekeeper-quarantine-block-or-windows-smartscreen-prompt) and [docs/reference.md#install](../reference.md#install).

## Stop and remove everything

Press `Ctrl+C` in every running master or worker terminal and quit the tray app (`oxideswarm-tray`) if open. **If you installed from a USB setup kit, run its uninstaller first** (`Uninstall OxideSwarm.cmd` on Windows, `Uninstall OxideSwarm.command` on macOS, `bash uninstall.sh` on Linux): it removes the kit's own install folder and autostart entry. Then follow the steps for your OS.

The steps below delete the cluster secret, keys, settings and workspaces. The temporary folder and these state folders are shared by **every OxideSwarm master and worker of the same user** on this machine, so stop all of them first, and keep the folders if you still use one of them.

If you unpacked a release archive by hand instead of using an installer, delete the folder you unpacked too.

### Windows

1. If you installed the background service, remove it from an **Administrator** PowerShell in the unpacked release zip. This also deletes its files in `C:\Program Files\OxideSwarm` and `C:\ProgramData\OxideSwarm`, among them a copy of the cluster secret:
   ```powershell
   powershell -ExecutionPolicy Bypass -File .\scripts\windows\uninstall_windows_service.ps1 -PurgeData
   ```
   The only logon entry that OxideSwarm creates is the value `OxideSwarmUsbWorker` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`. The uninstaller of the USB kit removes it.
2. If a worker ever ran with `--isolation fs` or `fs+net`, revoke its read-only ACL grants **before you delete anything**: the list of grants is `%USERPROFILE%\.oxideswarm\windows_acl_grants.txt`. The one-line installer does not install the script. Download it (it is also `scripts\windows\revoke-isolation-acls.ps1` in the release zip) and run it:
   ```powershell
   Invoke-WebRequest -UseBasicParsing -Uri https://raw.githubusercontent.com/DuongNAD/OxideSwarm/v0.5.1/windows/revoke-isolation-acls.ps1 -OutFile revoke-isolation-acls.ps1
   powershell -ExecutionPolicy Bypass -File .\revoke-isolation-acls.ps1
   ```
   Go on only when it ends without a warning. If it refuses or reports a failure, fix that and run it again.
3. Delete binaries, state, workspaces (`%LOCALAPPDATA%\oxideswarm`, the same folder as `OxideSwarm`) and leftover task folders:
   ```powershell
   Remove-Item -Recurse -Force "$env:LOCALAPPDATA\OxideSwarm", "$env:USERPROFILE\.oxideswarm", "$env:TEMP\rusty_grid" -ErrorAction SilentlyContinue
   ```
4. Remove the `OxideSwarm\bin` folder from your User `Path` environment variable if you added it.

### macOS

1. Stop and unload any user LaunchAgent or daemon you installed:
   ```bash
   launchctl bootout "gui/$(id -u)/com.oxideswarm.worker" 2>/dev/null || true
   rm -f ~/Library/LaunchAgents/com.oxideswarm.*.plist
   ```
   (If you installed the system LaunchDaemon, run `sudo bash scripts/macos/uninstall_mac_daemon.sh` from the unpacked release archive, or `packaging/macos/uninstall_mac_daemon.sh` from a repository checkout.)
2. Delete binaries, state, workspaces and leftover task folders:
   ```bash
   rm -rf ~/.local/bin/oxideswarm ~/.local/bin/oxideswarm-tray ~/.local/bin/rusty-grid ~/.local/bin/ox-mode \
     ~/.oxideswarm ~/Library/Caches/oxideswarm "${TMPDIR:-/tmp}/rusty_grid-$(id -u)"
   ```

### Linux

1. Stop and disable any user service you installed:
   ```bash
   systemctl --user disable --now oxideswarm-worker.service 2>/dev/null || true
   rm -f ~/.config/systemd/user/oxideswarm-worker.service && systemctl --user daemon-reload
   ```
2. Delete binaries, state, workspaces and leftover task folders:
   ```bash
   rm -rf ~/.local/bin/oxideswarm ~/.local/bin/oxideswarm-tray ~/.local/bin/rusty-grid ~/.local/bin/ox-mode \
     ~/.oxideswarm "${XDG_CACHE_HOME:-$HOME/.cache}/oxideswarm" "${TMPDIR:-/tmp}/rusty_grid-$(id -u)"
   ```

## Report your results (3 short questions)

Please answer three questions using the **[Tester trial report form](https://github.com/DuongNAD/OxideSwarm/issues/new?template=tester-report.yml)** (remove any real IP addresses, hostnames, tickets, or secrets before posting):

1. **Time (M15):** How many minutes did it take from the release page to your first remote result?
2. **Help (M16):** Did you reach the first result without help (`yes`/`no`, and where if you needed help)?
3. **Use again:** Would you use OxideSwarm again next week (`yes`/`no`/`maybe`)?
