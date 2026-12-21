<div align="center">

<img src="assets/logo.svg" alt="OxideSwarm" width="420">

**One Rust binary that turns the machines you own into a compute grid for builds, tests and coding agents.**

[![Release](https://img.shields.io/github/v/release/DuongNAD/OxideSwarm?style=flat-square&label=release)](https://github.com/DuongNAD/OxideSwarm/releases)
[![CI](https://img.shields.io/github/actions/workflow/status/DuongNAD/OxideSwarm/ci.yml?branch=master&style=flat-square&label=CI)](https://github.com/DuongNAD/OxideSwarm/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg?style=flat-square)](#license)
[![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey.svg?style=flat-square)](docs/reference.md#platform-support)

[Install](#install) · [Quick start](#quick-start) · [Guides](docs/guides/README.md) · [Reference](docs/reference.md) · [Security](docs/SECURITY.md) · [Roadmap](docs/ROADMAP.md)

</div>

Install `v0.5.0` (user-only, `SHA256SUMS` + provenance verified) and run a build or test on another machine:

```bash
# macOS / Linux (Windows PowerShell: see #install below)
curl -fsSLO https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.sh && bash install.sh
oxideswarm submit --workspace myproject --require-tool cargo --wait -- cargo test
```

## What it does

- **Runs builds and tests on your other machines.** `oxideswarm submit --workspace <NAME> -- cargo test`
  syncs the project to a worker and runs it there. The next run sends only the files that changed,
  and the worker reuses its `target/` directory.
- **Serves coding agents and multi-agent teams.** `oxideswarm mcp` is a Model Context Protocol server
  with 14 tools (`status`, `workers`, `submit`, `shard`, `task_result`, `task_logs`, `cancel`,
  `doctor`, `workspaces`, `plan_snapshot`, `task_claim`, `task_renew`, `task_release`, and `verify`),
  backed by a shared `.oxideswarm/plan.toml`, compare-and-swap git lease refs, and a fail-closed verification
  gate ([design 0111](docs/design/0111-team-plan-leases-and-verify-gate.md)).
- **Moves files in and out.** `submit --input` sends files and directories, and `--output` brings
  back the files its patterns select. A file the other side already holds is not sent again.
- **Fans out matrices and sharded test suites.** `oxideswarm submit --matrix os=macos,windows,linux -- ...`
  runs one task per cell across matching workers ([flags](docs/reference.md#oxideswarm-submit-flags)),
  and `oxideswarm shard --count N` distributes sharded runs with 1-based `OX_SHARD_INDEX`/`OX_SHARD_TOTAL`,
  `--fail-fast`, and JUnit XML merging ([guide](docs/guides/sharded-runs.md)).
- **Respects contributor machines.** Contributors can pause/resume workers with uncharged task
  hand-back, set CPU/hours/daily-budget/battery/GPU limits via `oxideswarm worker pause|resume|status|limits`
  ([guide](docs/guides/contributor-controls.md)). There is also a desktop tray app,
  `oxideswarm-tray` ([design 0112](docs/design/0112-tray-app-for-contributors.md)); the release
  archives do not include it, so for now you build it from source
  (`cargo build --release --locked -p oxideswarm_tray`).
- **Works across networks.** On a LAN, workers connect to the master over TCP. With `master --p2p`,
  machines on other networks connect through NAT or a relay (iroh QUIC), with no router ports to
  open. Traffic beyond loopback is authenticated and encrypted.
- **Isolates tasks.** With `worker --isolation fs`, a task can write only its own sandbox and cannot
  read the cluster secret, on macOS, Linux and Windows ([Is it safe?](docs/guides/is-it-safe.md)).

**Measured (2026-11-18):** a Mac and a Windows PC together ran the CPU workload W1 1.37 times as fast
as the faster machine alone (0.73 of their combined local throughput), and all 360 results matched the
local runs ([record](benchmarks/sweep/results/2026-11-18-w1-two-machines-lan.json),
[method](benchmarks/sweep/README.md)).

## Install

Install the pinned release (`v0.5.0`) for your user with the two-step installer (no `sudo`, no
background service, verifies `SHA256SUMS` before unpacking and `gh attestation verify` when `gh`
is installed and authenticated; warns and continues after `SHA256SUMS` if `gh` is not logged in):

```bash
# macOS / Linux (writes to ~/.local/bin by default; --dir <DIR> changes it)
curl -fsSLO https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.sh
bash install.sh
```

```powershell
# Windows (writes to %LOCALAPPDATA%\OxideSwarm\bin by default; --dir <DIR> changes it)
Invoke-WebRequest -UseBasicParsing -Uri https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.ps1 -OutFile install.ps1
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

Both scripts support `--version <VERSION>`, `--dir <DIR>`, `--gpu` (for the `-gpu` wgpu archive),
and `--dry-run` (Windows also accepts `-Version`, `-Dir`, `-Gpu`, `-DryRun`). Set
`OXIDESWARM_DOWNLOAD_BASE` to override the release download base URL for mirrors or tests.

Or download the archive for your system and `SHA256SUMS` by hand from the
[Releases page](https://github.com/DuongNAD/OxideSwarm/releases) (the latest is `v0.5.0`),
check both, unpack, and put the folder on your `PATH`:

```bash
# macOS / Linux (on Linux: sha256sum -c SHA256SUMS --ignore-missing)
shasum -a 256 -c SHA256SUMS --ignore-missing
gh attestation verify oxideswarm-0.5.0-aarch64-apple-darwin.tar.gz --repo DuongNAD/OxideSwarm
tar -xzf oxideswarm-0.5.0-aarch64-apple-darwin.tar.gz
```

```powershell
# Windows: compare the hash with its line in SHA256SUMS
(Get-FileHash .\oxideswarm-0.5.0-x86_64-pc-windows-msvc.zip -Algorithm SHA256).Hash
gh attestation verify .\oxideswarm-0.5.0-x86_64-pc-windows-msvc.zip --repo DuongNAD/OxideSwarm
Expand-Archive .\oxideswarm-0.5.0-x86_64-pc-windows-msvc.zip -DestinationPath C:\oxideswarm
```

The binaries are not code-signed or notarized yet (`ECO-5`). On macOS, a browser download carries a quarantine flag that must be
removed before the first start: `xattr -dr com.apple.quarantine oxideswarm-0.5.0-aarch64-apple-darwin`
(browser downloads only — verified on macOS Darwin `27.2.0` that binaries fetched via `scripts/install.sh`
and `curl` carry no `com.apple.quarantine` attribute). On Windows, a browser-downloaded `.zip` carries a Mark-of-the-Web stream that triggers SmartScreen ("More info" -> "Run anyway") and blocks PowerShell scripts until unblocked; after verifying `SHA256SUMS` (and `gh attestation verify`), run `Unblock-File -Path .\oxideswarm-0.5.0-x86_64-pc-windows-msvc.zip` before `Expand-Archive`.
Targets, the `-gpu` archives, what the attestation proves and the service installers:
[docs/reference.md](docs/reference.md#install).

Build from source (Rust 1.96 or newer; add `--features gpu-wgpu` for hardware GPU detection and the built-in `GpuCompute` benchmark):

```bash
cargo build --release --bin oxideswarm
```

## Quick start

On one machine, in three terminals. A master on loopback needs no secret.

```bash
oxideswarm master                         # cluster port 127.0.0.1:8088, dashboard http://127.0.0.1:8080
oxideswarm worker --workspaces            # connects to 127.0.0.1:8088
oxideswarm submit --wait -- hostname      # runs on the worker and prints its output
```

From the root of a Rust project, run its tests on a worker:

```bash
oxideswarm submit --workspace myproject --require-tool cargo --wait -- cargo test
```

Run it again: only changed files travel. The walk-through for two machines, with the expected output,
is [docs/guides/offload-cargo-test.md](docs/guides/offload-cargo-test.md).

## Add your other machines

Start the master with `--listen 0.0.0.0:8088`. The first start creates `~/.oxideswarm/cluster.secret`.
Then add each machine in one of three ways:

- **Same LAN:** run `oxideswarm invite --code` on the master and `oxideswarm join --code <N>-<word>-<word>`
  on the new machine, then compare the 6-digit check on both ([guide](docs/guides/add-a-machine.md)).
- **Another network:** start the master with `--p2p` and run `oxideswarm invite` on it (or create one in the dashboard **Members** tab). Send the
  `oxs1-invite:...` string by chat, paste it into `oxideswarm join` on the new machine, and approve it
  on the master with `oxideswarm members approve <PENDING_ID> --code <NNNNNN>` or in the dashboard **Members** tab
  ([design 0051](docs/design/0051-machine-identity-and-invites.md)).
- **Without a terminal:** `oxideswarm usb create <DIR> --machines <N>` writes an encrypted USB setup kit.
  One double-click on macOS or Windows installs, joins and starts a worker ([packaging/usb/README.md](packaging/usb/README.md)).

After a join, start the worker with `oxideswarm worker`, and check the whole cluster with
`oxideswarm doctor`. Other ways to connect (one join token, launchers, Windows service, Termux) are in
[docs/reference.md](docs/reference.md#set-up-a-cluster).

## For coding agents

Add `oxideswarm mcp` as a stdio MCP server in Claude Code, Codex or Cursor:
[docs/guides/mcp-client-setup.md](docs/guides/mcp-client-setup.md).

## Status and limits

- Tested: CI runs the full test suite on macOS, Windows and Linux for code pull requests (and
  lightweight Linux hygiene checks for docs-only pull requests, `CI-2`), and live runs between a Mac
  and a Windows PC are recorded. Intel Macs get a release build but no tests.
- The release binaries are not signed or notarized.
- Delivery is at least once: after a worker is lost, a task can run twice. One master, with no
  automatic failover.
- Anyone who holds the cluster secret can run commands on every worker. No independent security
  review has been published yet.
- Android: the app does not build yet (AND-1), and the Termux worker has not run on a device.
- No language model serving yet: release `0.6.0` ([design 0067](docs/design/0067-multi-node-llm-serving-and-admission.md)) is Design only.
- Built-in GPU compute (`GpuCompute`) is benchmark only (seeded matrix multiplication, no user WGSL
  kernels); user GPU workloads run as `Command` tasks ([docs/guides/gpu-workloads.md](docs/guides/gpu-workloads.md)).
- Mixed versions: upgrade the master first; it accepts peers one protocol version back.

The full list is in [docs/reference.md](docs/reference.md#status-and-limits), the plan in
[docs/ROADMAP.md](docs/ROADMAP.md).

## Documentation

- [docs/README.md](docs/README.md): index of every document and the writing standard
- [docs/reference.md](docs/reference.md): CLI flags, ports, environment variables, platform support,
  troubleshooting, measured results, development and tests
- [docs/guides/README.md](docs/guides/README.md): step-by-step guides organized into **Use OxideSwarm** and **Maintain OxideSwarm** (two machines, add a machine, Cargo offload, MCP, GPU work, relay, releases)
- [DEPLOYMENT.md](DEPLOYMENT.md): Agent Mesh deployment and upgrading a running grid
- [docs/guides/is-it-safe.md](docs/guides/is-it-safe.md): plain-language security overview for newcomers
- [docs/SECURITY.md](docs/SECURITY.md) & [SECURITY.md](SECURITY.md): threat model, cluster secret, ports, who runs tasks, and vulnerability reporting
- [CHANGELOG.md](CHANGELOG.md) and [docs/ROADMAP.md](docs/ROADMAP.md)

## How this project is built

Coding agents implement and review the code and tests; the project owner sets direction, decides open design questions, and reviews and approves every pull request and release (see [GOVERNANCE.md](GOVERNANCE.md)).

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md), [GOVERNANCE.md](GOVERNANCE.md), and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) first. A change to behaviour, a CLI flag, an environment variable or the wire format comes with a design record in [docs/design/](docs/design/) and an update of [docs/reference.md](docs/reference.md), in the same pull request.

## How to cite

If you use OxideSwarm in research, coursework, or a published project, please cite it using the
metadata in [CITATION.cff](CITATION.cff) (or GitHub's "Cite this repository" button).

## License

OxideSwarm is dual-licensed under:
* Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
* MIT License ([LICENSE-MIT](LICENSE-MIT))

You may choose either license at your option.
