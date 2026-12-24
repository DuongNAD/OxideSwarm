<div align="center">

<img src="assets/logo.svg" alt="OxideSwarm" width="360">

**One Rust binary that turns the machines you own into an isolated compute grid for builds, tests, and coding agents.**

For developers, students, and coding-agent users who want to offload builds and tests to a second laptop, desktop, or home server without cloud CI or Kubernetes.

**Your laptop stays free, and the change is tested on three systems** ([how, and what was measured](#what-it-does)).

[![Release](https://img.shields.io/github/v/release/DuongNAD/OxideSwarm?style=flat-square&label=release)](https://github.com/DuongNAD/OxideSwarm/releases)
[![CI](https://img.shields.io/github/actions/workflow/status/DuongNAD/OxideSwarm/ci.yml?branch=master&style=flat-square&label=CI)](https://github.com/DuongNAD/OxideSwarm/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg?style=flat-square)](#license)
[![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey.svg?style=flat-square)](docs/reference.md#platform-support)

[Quick start](#quick-start) · [Install](#install) · [Status & limits](#status-and-limits) · [Guides](docs/guides/README.md) · [Reference](docs/reference.md) · [Security](docs/SECURITY.md)

</div>

Install `v0.5.1` for your user (no `sudo`, checks `SHA256SUMS` and GitHub build provenance):

```bash
# macOS / Linux
curl -fsSLO https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.sh && bash install.sh
```

```powershell
# Windows (PowerShell)
Invoke-WebRequest -UseBasicParsing -Uri https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.ps1 -OutFile install.ps1; powershell -ExecutionPolicy Bypass -File .\install.ps1
```

Next: try [Quick start](#quick-start) on one machine, or walk through [offloading `cargo test` to a second machine](docs/guides/offload-cargo-test.md).

## Quick start

On one machine, in three terminals. A master on loopback needs no secret.

```bash
oxideswarm master                         # cluster port 127.0.0.1:8088, dashboard http://127.0.0.1:8080
oxideswarm worker --workspaces            # connects to 127.0.0.1:8088
oxideswarm submit --wait -- hostname      # runs on the worker and prints its output
```

If the shell does not find `oxideswarm`, add its folder to `PATH` first; the installer prints the line (macOS and Linux: `export PATH="$HOME/.local/bin:$PATH"`). If a task waits although a worker is connected, the machine is probably busy: the master sends no new task to a worker above 85 % host CPU (`oxideswarm master --max-host-cpu-pct`).

If port 8088 or 8080 is taken, choose others: `oxideswarm master --listen 127.0.0.1:18088 --web-ui-addr 127.0.0.1:18080`, and `--master 127.0.0.1:18088` for the other two commands. This worker runs tasks as your user without isolation; add `--isolation fs` to confine them ([Is it safe?](docs/guides/is-it-safe.md)).

From the root of a Rust project, run its tests on a worker:

```bash
oxideswarm submit --workspace myproject --require-tool cargo --wait -- cargo test
```

Run it again: only changed files travel, and the worker reuses its `target/` directory. The two-machine walk-through with recorded output is [docs/guides/offload-cargo-test.md](docs/guides/offload-cargo-test.md).

## What it does

- **Offloads builds and tests to your other machines.** `submit --workspace <NAME>` syncs a project to a worker; later runs send only changed files and reuse remote `target/`.
- **Serves coding agents.** `oxideswarm mcp` is a stdio Model Context Protocol server with 14 tools (`status`, `workers`, `submit`, `shard`, `task_result`, `task_logs`, `cancel`, `doctor`, `workspaces`, `plan_snapshot`, `task_claim`, `task_renew`, `task_release`, and `verify`) for Claude Code, Codex, and Cursor, plus shared `.oxideswarm/plan.toml` leases and a fail-closed verify gate ([guide](docs/guides/mcp-client-setup.md)).
- **Fans out matrices and sharded suites.** `submit --matrix os=macos,windows,linux` runs one task per cell, and `oxideswarm shard --count N` distributes test shards with `--fail-fast` and JUnit XML merging ([guide](docs/guides/sharded-runs.md)).
- **Deduplicates file transfers.** `submit --input` and `--output` send or fetch only files the other side does not already hold.
- **Respects contributor machines.** Pause or resume with uncharged task hand-back, set CPU, hours, battery, and GPU limits (`oxideswarm worker limits`, [guide](docs/guides/contributor-controls.md)), or use the `oxideswarm-tray` desktop tray app ([design 0112](docs/design/0112-tray-app-for-contributors.md)); the release archives do not include it, so for now you build it from source (`cargo build --release --locked -p oxideswarm_tray`).
- **Works across networks.** Direct TCP on a LAN, or `master --p2p` (iroh QUIC NAT/relay traversal) with no router port forwarding. Traffic beyond loopback is authenticated and encrypted.
- **Isolates tasks.** With `worker --isolation fs`, a task can write only its own sandbox and cannot
  read the cluster secret, on macOS, Linux and Windows ([Is it safe?](docs/guides/is-it-safe.md)).

**Measured (2026-12-24):** after a one-line edit, a Mac sent a release build and a test run to a Windows
PC and spent less than 0.1 CPU seconds on each, against 347 and 21.5 when it ran them itself. It was not
faster: the build took 1.9 times and the tests 1.06 times as long as on the Mac alone, because that PC
builds more slowly than the Mac ([records and conditions](benchmarks/grid/README.md#recorded-so-far-bench-4)).
To test on macOS, Windows and Linux in one call, connect a worker on each and use `submit --matrix`.

**Measured (2026-11-18):** a Mac and a Windows PC together ran the CPU workload W1 1.37 times as fast
as the faster machine alone (0.73 of their combined local throughput), and all 360 results matched the
local runs ([record](benchmarks/sweep/results/2026-11-18-w1-two-machines-lan.json),
[method](benchmarks/sweep/README.md)).

## Install

The two-step commands above install `v0.5.1` into `~/.local/bin` (macOS/Linux) or `%LOCALAPPDATA%\OxideSwarm\bin` (Windows) with no background service. Both `scripts/install.sh` and `scripts/install.ps1` verify `SHA256SUMS` before unpacking, run `gh attestation verify` when `gh` is logged in (warning and continuing after `SHA256SUMS` otherwise), and accept `--version`, `--dir`, `--gpu`, `--dry-run` (Windows: `-Version`, `-Dir`, `-Gpu`, `-DryRun`), plus `OXIDESWARM_DOWNLOAD_BASE` for mirrors or tests.

**Unsigned binaries:** Release binaries are not code-signed or notarized yet (`ECO-5`). Binaries fetched via `scripts/install.sh` (macOS/Linux) or `scripts/install.ps1` (Windows) carry no quarantine or Mark-of-the-Web flag; browser downloads need `xattr -dr com.apple.quarantine <DIR>` on macOS or `Unblock-File` before `Expand-Archive` on Windows (otherwise Gatekeeper blocks or SmartScreen prompts "More info" -> "Run anyway").

Manual archive downloads (`SHA256SUMS`, `gh attestation verify`), `-gpu` builds, background-service installers, and building from source (`cargo build --release --bin oxideswarm`, Rust 1.96+): [docs/reference.md#install](docs/reference.md#install).

## Add your other machines

Start the master with `--listen 0.0.0.0:8088` (first start creates `~/.oxideswarm/cluster.secret`), then join each machine in one of three ways:

- **Same LAN:** `oxideswarm invite --code` on the master and `oxideswarm join --code <N>-<word>-<word>` on the new machine, then compare the 6-digit check on both ([guide](docs/guides/add-a-machine.md)).
- **Another network:** `master --p2p` + `oxideswarm invite`, paste the `oxs1-invite:...` string into `oxideswarm join` on the new machine, and approve it on the master or in the dashboard **Members** tab ([design 0051](docs/design/0051-machine-identity-and-invites.md)).
- **Without a terminal:** `oxideswarm usb create <DIR> --machines <N>` creates an encrypted USB setup kit with one double-click installer on macOS or Windows ([packaging/usb/README.md](packaging/usb/README.md)).

After joining, run `oxideswarm worker --workspaces` and verify the cluster with `oxideswarm doctor`. More options (join token, launchers, Windows service, Termux): [docs/reference.md#set-up-a-cluster](docs/reference.md#set-up-a-cluster).

## For coding agents

Add `oxideswarm mcp` as a stdio MCP server in Claude Code, Codex, or Cursor: [docs/guides/mcp-client-setup.md](docs/guides/mcp-client-setup.md). The agent then runs a project's tests on a worker with one `submit` call ([example](docs/guides/mcp-client-setup.md#run-a-projects-tests-from-the-agent)).

## Status and limits

Read this before you install. Every line names the file that backs it.

- **Not code-signed by Apple or Microsoft.** Release binaries are neither signed nor notarized (`ECO-5` in [docs/ROADMAP.md](docs/ROADMAP.md)), so macOS Gatekeeper and Windows SmartScreen may warn on a browser download. The installers verify `SHA256SUMS` and GitHub build provenance. Releases from `v0.4.10` also carry `SHA256SUMS.sig`, signed offline with the project's own Ed25519 key ([docs/guides/cut-a-release.md](docs/guides/cut-a-release.md)).
- **Not on Homebrew, winget or crates.io.** Install with `scripts/install.sh` / `scripts/install.ps1` or build from source; the crates are `publish = false` in [Cargo.toml](Cargo.toml).
- **No independent security review.** None has been published ([docs/SECURITY.md](docs/SECURITY.md), [SECURITY.md](SECURITY.md)). Anyone who holds `cluster.secret` can run commands on every worker.
- **Isolation is off by default.** A task runs as the worker's own OS account unless you pass `worker --isolation fs` (or `fs+net`) ([docs/SECURITY.md](docs/SECURITY.md), [docs/reference.md](docs/reference.md#status-and-limits)).
- **Android has never run on a device.** The Android app does not build yet (`AND-1`) and the Termux worker has not run on a phone ([docs/reference.md](docs/reference.md#platform-support)).
- **No speed record against other tools.** The only recorded timings compare OxideSwarm with itself or with plain local runs ([benchmarks/grid](benchmarks/grid/README.md), [benchmarks/sweep](benchmarks/sweep/README.md), [offload guide](docs/guides/offload-cargo-test.md)); nothing here claims it is faster than distcc, sccache, Bazel or anything else.
- **One maintainer, mostly agent-written code.** The project has one human owner ([GOVERNANCE.md](GOVERNANCE.md)). Most code and tests are written by AI coding agents, who also review each other's pull requests, and a coordinator agent or the agents themselves merge them once CI is green; the owner sets scope and tags and signs releases ([docs/guides/is-it-safe.md](docs/guides/is-it-safe.md)).
- **Single master, at-least-once delivery.** No automatic failover, and a task can run twice after a worker drops. Upgrade the master first; it accepts peers one protocol version back.
- **Tested platforms.** CI runs on Linux, Apple Silicon macOS and Windows, and live Mac + Windows runs are recorded. Intel Macs get a release build without tests.
- **GPU and LLM scope.** Built-in `GpuCompute` is benchmark only (user GPU work runs as `Command` tasks, [guide](docs/guides/gpu-workloads.md)); multi-node LLM serving is Design only (`0.6.0`, [design 0067](docs/design/0067-multi-node-llm-serving-and-admission.md)).

Full list: [docs/reference.md#status-and-limits](docs/reference.md#status-and-limits). Plan: [docs/ROADMAP.md](docs/ROADMAP.md).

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

Coding agents write most of the code and tests. In practice today, agents review each other's pull requests, a coordinator agent or the agents themselves merge them once CI is green, and the project owner sets direction, decides open design questions, and tags and signs releases (see [Is it safe?](docs/guides/is-it-safe.md)).

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md), [GOVERNANCE.md](GOVERNANCE.md), and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) first. A change to behaviour, a CLI flag, an environment variable, or the wire format comes with a design record in [docs/design/](docs/design/) and an update of [docs/reference.md](docs/reference.md), in the same pull request.

## How to cite

If you use OxideSwarm in research, coursework, or a published project, please cite it using the metadata in [CITATION.cff](CITATION.cff) (or GitHub's "Cite this repository" button).

## License

OxideSwarm is dual-licensed under:
* Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
* MIT License ([LICENSE-MIT](LICENSE-MIT))

You may choose either license at your option.
