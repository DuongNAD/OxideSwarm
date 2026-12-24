# 0118: Remote update: check, verified download, atomic swap, and rolling worker updates

Status: Partial — Step 1 implemented (`UPD-1a` `#623`, `UPD-1b` `#622`, `UPD-1c` `#624` shipped in `v0.4.9`; offline owner Ed25519 release signing helper & pinned verifying key `Q111` / `#651` shipped in `v0.4.10`; Step 2 `UPD-2` remains open; Out under `Q116`)
Created: 2026-12-06    Updated: 2026-12-14

## Summary

Today OxideSwarm can only be upgraded by hand: carrying a USB setup kit (`packaging/usb/Update OxideSwarm.cmd` / `.command`), downloading a release archive manually, or re-running an installer (`DEPLOYMENT.md` section 3.5). There is no built-in `oxideswarm update` command and no way for a master to coordinate rolling worker updates over the network.

This record defines a two-step remote update architecture:

1. **Step 1 (`UPD-1`, `0.4.9`, no wire change):** a manual, user-initiated `oxideswarm update` CLI subcommand covering read-only version checks (`--check`), cryptographically verified archive downloads (`SHA256SUMS.sig` signed with the project's own ed25519 key plus SHA-256 hash verification and optional `gh attestation verify`), safe extraction with a pre-swap `--version` check, atomic binary swap keeping `<exe>.previous`, `--rollback`, and per-OS service/launcher restart (or exact manual restart hint). USB kit updaters (`Update OxideSwarm.cmd` / `.command`) call `oxideswarm update` when online and fall back to the stick's bundled archive only on offline/network failure or pre-`0.4.9` binaries.
2. **Step 2 (`UPD-2`, future `0.5.x` / Protocol 11, opt-in per worker):** master-driven rolling updates of opted-in workers (one worker at a time: drain -> verified update -> rejoin, never a downgrade), optionally serving verified archives through the master's content-addressed blob store.

## Context

- **What exists today (`0.4.8`):**
  - `release.yml` builds release archives (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`, each in standard and `-gpu` variants), publishes `SHA256SUMS`, and attaches GitHub build provenance attestations (`gh attestation verify`).
  - `DEPLOYMENT.md` 3.5 documents manual rolling upgrades (upgrade master first, then workers) using the one-version protocol compatibility window of [design 0083](0083-one-version-window.md).
  - `packaging/usb/Update OxideSwarm.cmd` and `Update OxideSwarm.command` replace local binaries strictly from archives carried on a USB stick ([design 0053](0053-usb-setup-kit.md)).
  - [design 0112](0112-tray-app-for-contributors.md) (`TRAY-2`) names "verified updates" as a future tray action, not yet implemented.
- **What is missing:**
  - A machine on another network (or a headless lab machine) cannot check whether a newer OxideSwarm release exists, verify a download without external scripts, swap binaries safely, or roll back a broken upgrade.
  - Relying solely on GitHub's `gh attestation verify` requires the `gh` CLI to be installed and logged in (or authenticated against GitHub's API) on every contributor machine, which USB-kit and lab machines usually lack.

## Goals

- **G1. Cryptographic integrity independent of transport or third-party CLIs.** Every downloaded archive is verified against an ed25519 signature over `SHA256SUMS` using a public key compiled into `oxideswarm`, then by SHA-256 of the archive bytes. Compromise of a CDN, DNS, mirror, or proxy cannot substitute a binary.
- **G2. Explicit consent and zero silent upgrades.** Nothing updates automatically in the background. `oxideswarm update` runs only when a person (or their explicit launcher/tray action) invokes it.
- **G3. Never downgrade.** Even when `--version <X>` is passed, a target version lower than the running binary's compiled SemVer is refused.
- **G4. Atomic swap and one-command rollback.** The previous executable is kept alongside the installed binary as `<exe>.previous` so `oxideswarm update --rollback` restores it cleanly without network access.
- **G5. Strict network and filesystem confinement.** Downloads enforce a host allowlist on every redirect hop, HTTPS-only for remote hosts, strict per-asset size caps, explicit timeouts, private `0700` temp staging, symlink/traversal refusal on archive extraction and swap, and zero writes outside the executable's directory and temp staging directory.
- **G6. Offline-testable without hitting GitHub.** Every check, download, verification failure, downgrade refusal, redirect escape, swap, and rollback path is verified against an in-process loopback fake GitHub Releases server; no automated test ever contacts real `api.github.com` or `github.com`.

## Non-goals

- Silent background auto-updates on worker start-up or timers (explicitly forbidden by D2).
- Generating or committing the production ed25519 private signing key from an agent session (owner-only offline ceremony; see `Q109` / `Q111`).
- Modifying `.github/workflows/release.yml` in Step 1 (`UPD-1a`/`1b`/`1c`); release signing in CI lives in its own Draft PR once the owner provisions the signing secret (`Q111`).
- Master-driven remote worker pushes in `0.4.9` (deferred to Step 2 / Protocol 11; see Section D and `Q110`).
- Android APK updates (handled separately under Android packaging).

## Decisions (2026-12-06)

The owner approved Step 1 (`UPD-1`) at the coordinator's recommended defaults on 2026-12-06 (subject to owner revision via `Q109`–`Q111`):

- **D1. Verification trust anchor — compiled-in project ed25519 key over `SHA256SUMS` (`SHA256SUMS.sig`) + optional `gh attestation`.**
  - *Options considered:*
    1. *`SHA256SUMS` over HTTPS only:* zero extra tooling, but trusts GitHub account/CDN TLS with no offline signature and fails completely for third-party mirrors or USB kits. Rejected.
    2. *`gh attestation verify` only (Sigstore/GitHub OIDC):* strong provenance, but requires the external `gh` binary (and often auth/rate-limit headroom) on every worker machine — unavailable on fresh Windows USB-kit machines. Rejected as sole verifier.
    3. *Project ed25519 signature (`SHA256SUMS.sig`) verified with a compiled-in verifying key (via `ring::signature::ED25519`, already in `rusty_grid_cli`), plus optional `gh attestation verify` when `gh` is present on `PATH` and downloading from GitHub:* zero external dependencies, works offline/with mirrors/with USB kits, tiny code surface (~100 lines), and layers Sigstore provenance when available. **Chosen.**
  - *Placeholder guard before owner key generation:* until the owner generates the offline release signing key (`Q109`/`Q111`), `RELEASE_SIGNING_PUBLIC_KEY` holds an explicit all-zero unset sentinel. Production builds fail closed with exit `21` ("release signing public key is not yet configured in this build") rather than silently skipping signature verification. Automated tests inject an ephemeral test public key strictly when `OXIDESWARM_UPDATE_BASE_URL` targets loopback (`127.0.0.1`, `[::1]`, or `localhost`).
- **D2. Manual trigger only; never downgrade.**
  - `oxideswarm update` runs only when invoked by a user (or an explicit launcher/kit/tray click).
  - SemVer comparison (`major.minor.patch`, plus optional pre-release ordering per SemVer 2.0.0) refuses `target < current` with exit `21`, even if `--version` explicitly asks for an older release. If `target == current`, `oxideswarm update` exits `0` ("Already up to date") without touching disk.
  - Without `--yes`, `oxideswarm update` prompts `[y/N]` on an interactive terminal and refuses to modify binaries on non-interactive stdin (exit `1`).
- **D3. Release source and mirror/test override.**
  - Default API base: `https://api.github.com/repos/DuongNAD/OxideSwarm` (`/releases/latest` or `/releases/tags/v<X.Y.Z>`).
  - Override strictly via `OXIDESWARM_UPDATE_BASE_URL` (for private mirrors or loopback test servers).
  - Non-loopback URLs must use `https://`; plain `http://` is accepted only for loopback (`127.0.0.1`, `[::1]`, `localhost`).
  - Redirect policy (up to 5 hops): every redirect target must stay on an allowlisted GitHub host (`api.github.com`, `github.com`, `objects.githubusercontent.com`, `release-assets.githubusercontent.com`, `github-releases.githubusercontent.com`) or the exact `(scheme, host, port)` of `OXIDESWARM_UPDATE_BASE_URL`, and may never downgrade `https://` to `http://`.

## Detailed Design

### A. Read-only check (`oxideswarm update --check`)

```text
oxideswarm update --check [--version <X.Y.Z>] [--json]
```

- Queries `<BASE>/releases/latest` (or `<BASE>/releases/tags/v<X.Y.Z>` when `--version` is given) using `tokio-rustls` + `rustls-native-certs` (same HTTP/1.1 TLS client pattern as `crates/cli/src/usb_kit.rs`, zero new TLS crates), `Accept: application/vnd.github+json`, `User-Agent: oxideswarm-cli/<ver>`, `15 s` connect timeout, `30 s` metadata timeout, and `1 MiB` response cap.
- Parses `tag_name` (stripping leading `v`), selects the matching asset name for `(COMPILE_TARGET_TRIPLE, cfg!(feature = "gpu-wgpu"))`:
  - `aarch64-apple-darwin` -> `oxideswarm-<ver>-aarch64-apple-darwin[-gpu].tar.gz`
  - `x86_64-apple-darwin` -> `oxideswarm-<ver>-x86_64-apple-darwin[-gpu].tar.gz`
  - `x86_64-pc-windows-msvc` -> `oxideswarm-<ver>-x86_64-pc-windows-msvc[-gpu].zip`
  - `x86_64-unknown-linux-gnu` -> `oxideswarm-<ver>-x86_64-unknown-linux-gnu[-gpu].tar.gz`
- Compares target SemVer against compiled `env!("CARGO_PKG_VERSION")`:
  - `target > current`: prints current/latest versions and asset name (or JSON), exits **`10`**.
  - `target == current`: prints up-to-date message (or JSON), exits **`0`**.
  - `target < current`: fails with downgrade error (exit **`21`**) when `--version` pinned an older tag, or exits `0` ("Current build is newer than latest release") for `--check` without `--version`.
- Never writes any file and never prompts.

### B. Verified download and safe extraction

```text
oxideswarm update [--version <X.Y.Z>] [--yes] [--no-restart] [--json]
```

1. **Metadata & consent:** runs the same lookup and asset selection as `--check`. Refuses downgrades (`target < current`, exit `21`); exits `0` immediately if `target == current`. Confirms `[y/N]` unless `--yes` is set.
2. **Private staging dir:** creates a temp directory with mode `0700` on Unix (private ACL on Windows) and deletes it on drop.
3. **Bounded downloads:**
   - `SHA256SUMS`: max `64 KiB`, `30 s` timeout.
   - `SHA256SUMS.sig`: max `4 KiB`, `30 s` timeout; accepts either raw 64-byte ed25519 signature or UTF-8 hex (128 hex chars) / standard base64 decoding to 64 bytes.
   - Archive asset: max `256 MiB`, `300 s` timeout, streamed directly to `<staging>/<asset_name>` while computing its SHA-256 incrementally.
4. **Signature-first verification (fail closed, exit `21`):**
   - Verifies `ed25519_verify(pubkey, sha256sums_bytes, sig_64)` **before** parsing `SHA256SUMS` or inspecting the archive.
   - Parses `SHA256SUMS` (`<64-hex>  <filename>` or `<64-hex> *<filename>`), rejects duplicate conflicting entries for the target asset, and compares the archive's computed SHA-256 in constant time (`ring` / fixed-length byte compare).
   - If downloading from default GitHub (no `OXIDESWARM_UPDATE_BASE_URL`) and `gh` is on `PATH`, runs `gh attestation verify <archive> --repo DuongNAD/OxideSwarm` as a secondary check (failures are reported as verification errors; missing `gh` is logged as skipped, never failing a valid ed25519 signature).
5. **Safe extraction:**
   - `.tar.gz` (macOS/Linux) and `.zip` (Windows) are parsed in pure safe Rust (`flate2` + minimal bounded ustar/PAX tar reader and bounded zip central-directory reader; `#![deny(unsafe_code)]`).
   - Refuses any entry with `..`, leading `/` or drive prefix, symlinks, hardlinks, device nodes, or uncompressed size > `128 MiB`.
   - Extracts `oxideswarm` (or `oxideswarm.exe` on Windows) into `<staging>/extracted/`, sets mode `0755` on Unix, and runs `<staged_exe> --version` (`5 s` timeout) verifying that stdout contains the target version string before touching the installed binary!

### C. Per-OS replace-and-restart and rollback

```text
oxideswarm update --rollback [--yes] [--no-restart] [--json]
```

Cross-platform contract in `crates/cli/src/update/apply.rs`:

- `previous_exe_path(current_exe: &Path) -> PathBuf`: appends `.previous` to the filename (`oxideswarm` -> `oxideswarm.previous`; `oxideswarm.exe` -> `oxideswarm.exe.previous`).
- `apply_binary_swap(current_exe, staged_exe, no_restart) -> Result<SwapResult, UpdateError>`
- `rollback_binary_swap(current_exe, no_restart) -> Result<SwapResult, UpdateError>`

Platform behavior:

- **macOS (`apply_unix.rs`, `UPD-1a`):**
  - Verifies neither `current_exe` nor `previous_exe` is a symlink (`symlink_metadata`).
  - Stages a copy of `staged_exe` into a sibling temp file in `current_exe.parent()` (guaranteeing same-filesystem atomic `rename`, mode `0755`, `O_NOFOLLOW`/`create_new`).
  - Copies `current_exe` to a sibling temp file and atomically renames it to `<exe>.previous` (preserving mode `0755`), then atomically renames the staged new binary onto `current_exe`.
  - Unless `--no-restart`, checks per-user `launchd` agents (`launchctl print gui/<uid>/com.oxideswarm.worker` and `com.oxideswarm.tray`): if loaded, triggers `launchctl kickstart -k gui/<uid>/<label>` so `launchd` restarts the process with the new binary; otherwise returns `RestartAction::ManualHint` with the exact restart command.
- **Linux (`apply_unix.rs`, `UPD-1a`):**
  - Same atomic same-filesystem backup + rename swap as macOS.
  - Unless `--no-restart`, checks `systemctl --user is-active oxideswarm-worker.service` (and `oxideswarm-master.service` if active) and runs `systemctl --user restart <unit>`, or returns `RestartAction::ManualHint`.
- **Windows (`apply_windows.rs`, `UPD-1b`, owned by `agent-win`):**
  - Windows locks a running `.exe` against overwrite/delete, but allows renaming it on the same volume (`MoveFileExW` / `fs::rename`): renames running `oxideswarm.exe` -> `oxideswarm.exe.previous` (removing any stale non-symlink `.previous` first), then moves staged `oxideswarm.exe` into `current_exe`.
  - If the move fails after renaming the old binary, immediately renames `oxideswarm.exe.previous` back to `oxideswarm.exe`.
  - Unless `--no-restart`, detects the `OxideSwarmWorker` Windows service (restarts via service control / `sc` when permitted) or `windows/oxctl.ps1` PID files under `%OXIDESWARM_HOME%\run`, otherwise returns `RestartAction::ManualHint`. The script runs only from `<exe folder>`, `<exe folder>\scripts\windows` (the release zip) or a source checkout (`<repo>\target\<profile>`), because it runs with `-ExecutionPolicy Bypass` and other accounts may own the folders above an install (since 2026-12-23).
- **The other programs of the archive (`companions.rs`, since 2026-12-24):**
  - An install holds `oxideswarm`, `rusty-grid` (the same program) and `ox-mode`. Up to `0.5.1` an update replaced only the program that ran it, so `rusty-grid` kept the old version without a notice, also where a service runs `rusty-grid`.
  - Each of the three that is a regular file beside the updated program is taken from the same verified archive, passes the same `--version` check and gets its own `<exe>.previous`. A missing one is not added and a link is left alone.
  - They are replaced before the main program, because the last step restarts the service. If the main program cannot be replaced, they are restored. One that cannot be replaced is named in the report and does not stop the update.
  - A file with one of the names that does not print an OxideSwarm version, such as a wrapper script of the user, is not touched.
  - `--rollback` restores one from its backup only if that backup has the same version as the backup of the main program. Otherwise it is named and keeps its version.
  - The old program runs the update, so the first update from `0.5.1` or older still leaves them behind. When the main program is up to date, `update` and `update --check` name those with another version.
- **USB setup kit (`UPD-1c`, owned by `agent-win-2`):**
  - `packaging/usb/Update OxideSwarm.cmd` and `packaging/usb/Update OxideSwarm.command` invoke `<installed oxideswarm> update --yes` first.
  - Exit `0`: updated over the network (done).
  - Exit `20` (network/offline error) or exit `2` (older binary without `update` subcommand): prints a clear message and falls back to installing from the USB stick's bundled verified archive.
  - Exit `21` (cryptographic verification failure / downgrade / tampered artifact): **fails closed** with a loud warning and does not silently mask the failure.

### D. Step 2 (future Protocol 11): master-driven rolling update of workers

Not built in `0.4.9`; documented here so Step 1's interfaces stay forward-compatible:

- **Opt-in per worker:** a worker opts in explicitly via `--allow-remote-update` (default **off**; never remotely updated unless the machine's owner enables it). Opted-in workers advertise `opt:remote-update` (or a Protocol 11 capability bit).
- **One-at-a-time rolling drain:** an admin runs `oxideswarm cluster update --version <X.Y.Z>` (or `--rolling`). The master validates `X.Y.Z <= master_version` (master-first invariant of `DEPLOYMENT.md` 3.5 and [design 0083](0083-one-version-window.md)) and `X.Y.Z > worker_version` (never downgrade), then for each opted-in worker sequentially:
  1. Puts the worker in draining state (stops scheduling new tasks; waits up to drain grace for running tasks to finish or hands them back cleanly without charging retries).
  2. Sends `MasterMessage::RequestSelfUpdate { target_version, expected_sha256sums_sig, blob_id: Option<BlobId> }` (Protocol 11).
  3. The worker still executes the **exact same `UPD-1` ed25519 signature + SHA-256 verification** locally using its own compiled-in public key — even a compromised master cannot push an unsigned or trojanized binary!
  4. Optional blob-store transport: the master may pre-cache the release archive + `SHA256SUMS` + `SHA256SUMS.sig` in its content-addressed blob store so workers without direct Internet access fetch bytes over the cluster link and verify them locally with the project's ed25519 key.
  5. The master waits for the worker to reconnect advertising `target_version` and pass a liveness probe before moving to the next worker; on failure, the rolling update pauses and reports the failing worker without touching the remaining fleet.

### E. Exit Codes Summary

| Exit Code | Constant | Meaning |
| :--- | :--- | :--- |
| `0` | — | Up to date, update applied, or rollback applied |
| `1` | — | General error, user declined prompt, non-interactive without `--yes`, or missing `.previous` |
| `2` | — | CLI parse error (also returned by `<= 0.4.8` binaries lacking `update`) |
| `10` | `UPDATE_AVAILABLE_EXIT_CODE` | `--check`: newer version available |
| `20` | `UPDATE_NETWORK_ERROR_EXIT_CODE` | Network / DNS / connect / timeout / HTTP 5xx transport error (safe offline fallback trigger) |
| `21` | `UPDATE_VERIFY_ERROR_EXIT_CODE` | Signature invalid/missing, key unconfigured, SHA-256 mismatch, downgrade, redirect host escape, size cap, or malformed/unsafe archive (fail closed) |

## Open Owner Decisions

- **`Q109` (signing key custody & rotation):** Should the project's ed25519 release signing key live strictly offline (hardware/encrypted keystore used at tag time) with a 2-key rotation window (current + next verifying key compiled into `oxideswarm` for one minor cycle before retiring the old key)? *Recommended: yes — offline root key + 2-key overlap window.*
- **`Q110` (Step 2 master-driven rolling update opt-in & Protocol 11):** Should Step 2 master-driven rolling worker updates require explicit per-worker `--allow-remote-update` (default off) and ride on Protocol 11 (after `0.5.0` train), with optional master blob-store mirror for air-gapped/NAT workers? *Recommended: yes — opt-in default off, worker always verifies project ed25519 signature locally.*
- **`Q111` (`release.yml` signing step):** Should `release.yml` sign `SHA256SUMS` automatically in GitHub Actions using a protected environment secret (`RELEASE_SIGNING_ED25519_KEY` requiring owner approval on tag), or should the owner sign `SHA256SUMS.sig` locally offline and upload it to the GitHub Release? *Recommended: owner-approved protected GitHub Actions environment secret (or offline upload fallback) so every tagged release ships `SHA256SUMS.sig` consistently.*

## Verification Plan

- **Unit & integration tests (`crates/cli/src/update/` + `tests/update_e2e.rs`, zero real GitHub calls):**
  - SemVer comparison, downgrade refusal (even with `--version`), equal-version no-op, target triple & `-gpu` asset selection.
  - Loopback fake GitHub Releases server (`rusty_grid_cli::update::test_server`):
    - `--check` up-to-date (`exit 0`) vs newer available (`exit 10`, JSON output).
    - Tampered `SHA256SUMS.sig`, missing signature, tampered archive bytes (SHA-256 mismatch), unconfigured placeholder key, non-loopback test key rejection -> all fail closed with **`exit 21`** and never touch installed binary.
    - Cross-host redirect escape (`127.0.0.1` -> `evil.example`) and oversized asset -> fail closed with **`exit 21`**.
    - Unreachable / HTTP 500 server -> **`exit 20`**.
    - Archive extraction refuses `../escape`, absolute paths, and symlink entries -> **`exit 21`**.
    - Full happy-path update on Unix (`apply_unix.rs`): verifies signature + hash + staged `--version` smoke check, swaps fake binary atomically, writes `<exe>.previous`, verifies new binary runs, then `--rollback` restores the old binary cleanly (`exit 0`).
  - Windows (`UPD-1b`): same fake-server E2E plus locked running `.exe` rename-and-swap + rollback + service/oxctl restart tests.
  - USB kit (`UPD-1c`): `tests/test_launcher_scripts.py` verifies exit `0` skips USB archive, exit `20` and exit `2` fall back cleanly to USB archive, and exit `21` aborts loudly.
