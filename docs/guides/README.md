# OxideSwarm Guides

Step-by-step runbooks for running OxideSwarm clusters and maintaining the project. Every guide lives in `docs/guides/` (nothing is moved) and follows the writing standard in [docs/README.md](../README.md).

## Use OxideSwarm

### Set up a cluster and add machines

- [Run a macOS machine and a Windows machine as one cluster](two-machine-cluster.md) — install `v0.4.10`, connect two machines, and verify with `oxideswarm doctor`.
- [Is OxideSwarm safe to run?](is-it-safe.md) — plain-language guide to what workers run, encryption, `--isolation fs|fs+net` per OS, leaving a cluster, and reporting vulnerabilities.
- [Add a machine on a LAN with a short code](add-a-machine.md) — enrol machines with a spoken pairing code (`invite --code` / `join --code`) or an encrypted USB setup kit (`oxideswarm usb create`).
- [Move the master to another machine](move-the-master.md) — hand an existing master's queue, blobs, members, and cluster identity over to another host with `oxideswarm handover give` and `oxideswarm handover take`.
- [Troubleshoot first-run problems](troubleshooting.md) — diagnose and fix common first-run setup, firewall, authentication, Windows ACL/AppContainer, pairing, and upgrade issues verified on `v0.4.10`.
- [How OxideSwarm compares to other tools](how-it-compares.md) — sourced, neutral comparison with distcc, sccache-dist, Bazel/BuildBuddy, cargo-remote/SSH, Ray/Dask, HTCondor/Nomad, and BOINC.
- [Run a self-hosted iroh relay](self-hosted-relay.md) — operate your own `iroh-relay` and point master, workers, and clients at it with `--relay-url`.
- [Pause a worker and control contributed compute](contributor-controls.md) — pause/resume with uncharged hand-back, set CPU/hours/daily-budget/battery/metered limits, and toggle `no_gpu_tasks`.
- [What running an OxideSwarm worker means on your machine (Draft)](contributor-consent.md) — plain contributor consent sheet covering what runs, under which account, isolation, power/network use, and how to stop or uninstall.
- [Run a one-week friend trial of the 0.4.9 kit (Draft)](friend-trial-049.md) — seven-day cohort plan for USB kits and verified updates (`TRIAL-1`).

### Coding agents, builds, and test suites

- [Offload cargo test to another machine](offload-cargo-test.md) — sync a local Rust checkout into a persistent `--workspaces` worker and reuse `target/` from CLI or MCP.
- [Connect an MCP coding client to OxideSwarm](mcp-client-setup.md) — wire `oxideswarm mcp` over stdio in Claude Code, Codex, or Cursor.
- [Let a coding agent test on Windows from a Mac](coding-agent-test-on-windows-from-mac.md) — drive `oxideswarm mcp` from macOS onto an isolated Windows 11 worker (`os: "windows"`, `isolation: "fs"`) with a recorded `v0.4.10` run (`ADOPT-4`).
- [Run sharded tests across workers](sharded-runs.md) — fan out test suites with `oxideswarm shard`, `OX_SHARD_INDEX` / `OX_SHARD_TOTAL`, and `--junit-out` XML merging.
- [Rust workspace build-once on the grid](rust-workspace-build-once.md) — build a multi-crate Rust workspace once per `(os, arch)` (`shard --build-once --build-once-mode cargo`) and run test binaries across workers.
- [Run your test matrix on several machines](test-matrix-on-the-grid.md) — fan out `submit --matrix` cells across OS/arch/tag targets and re-run failed cells.
- [Coordinate coding agents with a shared plan, git leases, and the verify gate](team-plan-and-verify-gate.md) — `.oxideswarm/plan.toml`, compare-and-swap lease refs, and fail-closed `oxideswarm verify`.
- [Build and shard C/C++ CMake and CTest suites on the grid](cmake-ctest-on-the-grid.md) — incremental CMake builds in a persistent workspace plus sharded CTest runs.
- [Run Python tests in shards on the grid](python-tests-on-the-grid.md) — fan out `pytest` or stdlib `unittest` across isolated workers with `--junit-out`.
- [Run a Node.js test suite in shards](nodejs-tests-on-the-grid.md) — fan out `node:test` suites across isolated workers with `--junit-out`.

### Batch, data, media, and GPU workloads

- [Run a Python script on a chosen machine](python-script-on-a-chosen-machine.md) — stage scripts and data onto a targeted worker with `--worker`, `--env`, and `--output-dir`.
- [Run batch file jobs on Windows workers](batch-files-on-windows.md) — stage files onto isolated Windows workers, collect outputs, and handle retries/evacuations.
- [Aggregate logs and metrics across workers with `oxideswarm mapreduce`](mapreduce-on-the-grid.md) — partition files across workers with custom or built-in mappers and reducers.
- [Run a verified deterministic parameter sweep on the grid](verified-parameter-sweep-on-the-grid.md) — fan out sweeps with `shard` and cross-check outputs across workers with `--verify` / `--verify-file`.
- [Run GPU workloads under OS isolation](gpu-workloads.md) — run CUDA, OptiX, Metal, `wgpu`, Blender, or PyTorch command tasks with `--vram-mb` and `--isolation-read-dir`.
- [Render Blender frames across workers](blender-frames-on-the-grid.md) — single-frame and sharded multi-frame Blender Cycles renders under Windows isolation.
- [Process an image batch across workers](image-batch-processing-on-the-grid.md) — parallel Pillow PNG-to-WebP thumbnail processing with BLAKE3 warm re-runs.
- [Transcode a directory of videos with ffmpeg](transcode-videos-with-ffmpeg.md) — single-video and sharded multi-video ffmpeg transcoding verified with `ffprobe`.

## Maintain OxideSwarm

- [Cut a release](cut-a-release.md) — release preparation, tagging, `SHA256SUMS` / provenance verification, and cross-platform archive smoke tests (`LV-15`).
- [Repository housekeeping before `0.5.0` (owner checklist)](repo-housekeeping.md) — delete merged branches, branch protection, Dependabot updates, and parked feature PRs (`Q116`).
- [OpenSSF Best Practices & Supply-Chain Readiness Checklist](openssf-best-practices-checklist.md) — supply-chain audit (`LV-5`) and Passing-level evidence checklist.
- [Coordinate two coding agents across macOS and Windows via Google Drive](multi-agent-collaboration.md) — shared hub workflow, `scripts/agent_bridge.py`, claims, and diagnostics.
- [Prompts for the 0.4.x stability milestone](stability-0.4.x-handoff.md) — historical self-contained agent prompts for the `0.4.6` stability push (`Q80`).
- [Post-0.4.6 root causes, merge order, and single-Mac work queue](post-0.4.6-handoff.md) — historical root-cause handoff and merge queue after `0.4.6`.
