# Try OxideSwarm on Your Own Machines

> **Safety rules — read first ([Is OxideSwarm safe to run?](is-it-safe.md))**
> - Run OxideSwarm **only on machines you own**.
> - **Never join a cluster operated by someone you do not know** — a worker runs arbitrary commands sent by its master.
> - Always start workers with **`--isolation fs`** (task sandbox) on everyday machines.
> - **Never use `--insecure` off loopback** (`127.0.0.1`).
> - **Never expose the `agent-mesh hub`** (unencrypted `ws://`, no OS sandbox) to a LAN or the Internet.

## Who this is for

Anyone with **two or more machines you own** (Windows, macOS, or Linux) who wants to test offloading builds, tests, or scripts from one machine to another on your own network. Release binaries are not code-signed yet and no independent security audit has been published ([is-it-safe.md](is-it-safe.md)).

## Follow the short path (8 steps)

Start from the [GitHub Releases page](https://github.com/DuongNAD/OxideSwarm/releases/latest) and note the time when you begin (for question 1 below):

- **Rust `cargo test` offload (recommended, <= 10 steps):** follow [Offload cargo test to another machine](offload-cargo-test.md).
- **General two-machine smoke test (no Rust project needed):** follow [Run a macOS machine and a Windows machine as one cluster](two-machine-cluster.md).

## SmartScreen and Gatekeeper prompts (unsigned binaries)

Because release archives are not code-signed or notarized yet, your OS may warn if you download them with a web browser:

- **Windows:** Defender SmartScreen shows **"Windows protected your PC"** on a browser-downloaded `.zip` extracted via File Explorer, or PowerShell blocks a browser-downloaded `.ps1`.
- **macOS:** Gatekeeper shows **`"oxideswarm" Not Opened`** / **"developer cannot be verified"** on a browser-downloaded archive.

Using the one-line installers (`scripts/install.ps1` via `Invoke-WebRequest` on Windows; `scripts/install.sh` via `curl` on macOS) avoids Mark-of-the-Web and quarantine flags. Always verify `SHA256SUMS` first; full step-by-step commands (`Unblock-File`, `xattr -dr com.apple.quarantine`, and GUI steps) are in [Troubleshooting §5](troubleshooting.md#5-macos-gatekeeper-quarantine-block-or-windows-smartscreen-prompt) and [docs/reference.md#install](../reference.md#install).

## Stop and remove everything

Press `Ctrl+C` in any running master or worker terminal, quit the tray app (`oxideswarm-tray`) if open, and remove every file for your OS:

### Windows

1. If you ran a worker with `--isolation fs`, revoke recorded read-only toolchain ACL grants first: `powershell -ExecutionPolicy Bypass -File scripts\windows\revoke-isolation-acls.ps1` (if you used a USB kit, double-click `Uninstall OxideSwarm.cmd` instead).
2. Stop/remove any optional service or logon entry you installed: `sc.exe stop OxideSwarmWorker`, `sc.exe delete OxideSwarmWorker`, and remove any `OxideSwarm` entry under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
3. Delete binaries, cache, and state:
   ```powershell
   Remove-Item -Recurse -Force "$env:LOCALAPPDATA\OxideSwarm", "$env:LOCALAPPDATA\oxideswarm", "$env:LOCALAPPDATA\OxideSwarm-USB", "$env:USERPROFILE\.oxideswarm" -ErrorAction SilentlyContinue
   ```
4. Remove the `OxideSwarm\bin` folder from your User `Path` environment variable if added.

### macOS

1. Stop and unload any user LaunchAgent or daemon you installed:
   ```bash
   launchctl bootout "gui/$(id -u)/com.oxideswarm.worker" 2>/dev/null || true
   rm -f ~/Library/LaunchAgents/com.oxideswarm.*.plist
   ```
   (If you installed the system LaunchDaemon, run `sudo bash packaging/macos/uninstall_mac_daemon.sh`; if you used a USB kit, double-click `Uninstall OxideSwarm.command`.)
2. Delete binaries, cache, and state:
   ```bash
   rm -rf ~/.local/bin/oxideswarm ~/.local/bin/oxideswarm-tray ~/.local/bin/rusty-grid ~/.local/bin/ox-mode ~/.oxideswarm ~/Library/Caches/oxideswarm
   ```

### Linux

1. Stop and disable any user service you installed (the shipped USB kit unit is `oxideswarm-usb-worker.service`; or run `bash packaging/usb/uninstall.sh`):
   ```bash
   systemctl --user disable --now oxideswarm-usb-worker.service oxideswarm-worker.service 2>/dev/null || true
   rm -f ~/.config/systemd/user/oxideswarm-usb-worker.service ~/.config/systemd/user/oxideswarm-worker.service && systemctl --user daemon-reload
   ```
2. Delete binaries, cache, and state:
   ```bash
   rm -rf ~/.local/bin/oxideswarm ~/.local/bin/oxideswarm-tray ~/.local/bin/rusty-grid ~/.local/bin/ox-mode ~/.oxideswarm ~/.cache/oxideswarm
   ```

## Report your results (3 short questions)

Please answer three questions using the **[Tester trial report form](https://github.com/DuongNAD/OxideSwarm/issues/new?template=tester-report.yml)** (remove any real IP addresses, hostnames, tickets, or secrets before posting):

1. **Time (M15):** How many minutes did it take from the release page to your first remote result?
2. **Help (M16):** Did you reach the first result without help (`yes`/`no`, and where if you needed help)?
3. **Use again:** Would you use OxideSwarm again next week (`yes`/`no`/`maybe`)?
