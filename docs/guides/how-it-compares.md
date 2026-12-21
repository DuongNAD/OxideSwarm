# How OxideSwarm compares to other tools

This page compares OxideSwarm with established distributed build, remote execution, cluster scheduling, and volunteer-computing tools. Facts about other projects come from their own official documentation (each linked with the date read). No speedup or benchmark claim is made without a recorded run.

**Context on OxideSwarm:** OxideSwarm is a young project (`v0.5.0`, released 2026-12-21) built around a single Rust binary for turning a handful of machines you own — such as a macOS laptop and a Windows desktop — into an authenticated compute grid for builds, test suites, batch tasks, and MCP coding agents. Its release binaries are not code-signed or notarized yet, and most of the codebase was written with AI coding agents under human review and automated tests (see [README.md](../../README.md#status-and-limits)).

## Quick summary

| Tool | Primary focus | Pick it instead of OxideSwarm when… |
|---|---|---|
| **distcc** | Distributed C / C++ / Objective-C compilation | You want battle-tested per-translation-unit C/C++ compile distribution on Linux/Unix build farms. |
| **sccache-dist** | Compiler cache + distributed C/C++/Rust compilation | You want transparent `RUSTC_WRAPPER` / `CC` object-level caching and distributed compilation on Linux build servers. |
| **Bazel + BuildBuddy** | Hermetic build graph + Remote Build Execution (RBE) | Your team already uses Bazel and wants action-level remote execution, shared remote caching, and a hosted/enterprise UI. |
| **cargo-remote / `ssh` + `rsync`** | Offloading `cargo` commands to one SSH host | You have one Linux/macOS SSH server you already manage and only want to push a single Rust repo there. |
| **Remote Compilation Helper (RCH)** | Offloading coding agents' build commands to remote workers over SSH | Your agents run on Linux or macOS and you want their ordinary build commands rewritten by a hook, with no tool to call. |
| **Imbue Offload** | Running a test suite in parallel cloud sandboxes | You want to split a pytest, cargo-nextest or vitest suite over many cloud sandboxes and are willing to pay for the compute. |
| **Ray / Dask** | Distributed Python compute & data/ML libraries | Your workload is Python functions, actors, DataFrames, or ML training/serving rather than arbitrary shell/Cargo commands. |
| **HTCondor / HashiCorp Nomad** | Mature institutional HTC / multi-region workload orchestration | You operate a university HPC pool, data-center fleet, or production service/container orchestrator. |
| **BOINC** | Large-scale public volunteer scientific computing | You are recruiting thousands of untrusted public volunteers to run signed scientific project apps. |

---

## 1. distcc

- **Official docs (read 2026-12-15):** [distcc.org](https://distcc.org/), [github.com/distcc/distcc](https://github.com/distcc/distcc) (including `man distcc` and `README.pump`).
- **What distcc does better:**
  - Decades of real-world use distributing C, C++, and Objective-C compilation across Unix machines at individual compilation-unit granularity.
  - Pump mode distributes both preprocessing and compilation using a dedicated include server on the client workstation, plugging directly into existing `make` / `ninja` builds.
- **Where OxideSwarm differs:**
  - OxideSwarm runs whole commands (`cargo test`, CMake/CTest, `pytest`, shell scripts, GPU jobs) inside persistent per-project workspaces or per-task sandboxes rather than wrapping individual C/C++ compiler invocations.
  - OxideSwarm runs on macOS, Windows, and Linux with built-in authentication/encryption, OS task isolation (`--isolation fs`), NAT traversal (`--p2p`), and an MCP server (`oxideswarm mcp`).
- **When to pick distcc:** You build large C/C++ codebases on Unix/Linux machines on a trusted LAN and want drop-in per-file compiler fan-out with minimal workflow changes.

---

## 2. sccache (`sccache-dist`)

- **Official docs (read 2026-12-15):** [mozilla/sccache `DistributedQuickstart.md`](https://github.com/mozilla/sccache/blob/main/docs/DistributedQuickstart.md) and [`Distributed.md`](https://github.com/mozilla/sccache/blob/main/docs/Distributed.md).
- **What `sccache-dist` does better:**
  - Transparent compiler wrapper (`RUSTC_WRAPPER=sccache`, `CC="sccache gcc"`) that combines shared compilation caching (local disk, S3, GCS, Redis, etc.) with fine-grained distributed compilation across worker nodes.
  - Mature compiler-level cache hit rates across branches and developers, with Linux `bubblewrap` sandboxing and JWT/token auth between client, scheduler, and build servers.
- **Where OxideSwarm differs:**
  - According to Mozilla's official quickstart, `sccache-dist` build servers target Linux with `bubblewrap` (or FreeBSD `pot`) and typically require root privileges on build servers, whereas OxideSwarm runs user-space workers on macOS, Windows, and Linux without `sudo`.
  - OxideSwarm executes full test suites, link steps, and arbitrary non-compiler tasks (plus workspace sync, matrix/sharded runs, and MCP tools); `sccache` focuses on compiler invocations and does not run test binaries remotely.
- **When to pick `sccache-dist`:** You have Linux build servers and want transparent object-level compilation caching and compiler fan-out integrated directly into `cargo` or C/C++ builds. (The two tools can also complement each other: a remote OxideSwarm worker can itself use `sccache` locally.)

---

## 3. Bazel + BuildBuddy Remote Execution

- **Official docs (read 2026-12-15):** [bazel.build](https://bazel.build/), [BuildBuddy Documentation Portal](https://www.buildbuddy.io/docs/introduction).
- **What Bazel + BuildBuddy do better:**
  - True hermetic build graphs with action-level Remote Build Execution (RBE) over standard gRPC APIs, fine-grained remote action caching, custom execution containers, live action timelines, and managed cloud or enterprise Kubernetes deployments.
  - Proven at very large monorepo and CI team scale across multi-platform worker fleets (Linux, macOS, GPU).
- **Where OxideSwarm differs:**
  - OxideSwarm does not require migrating a project's build system to Bazel (`BUILD` / `MODULE.bazel` / explicit hermetic toolchains): it syncs an existing `Cargo.toml` (or CMake/Python/Node) checkout into a persistent worker workspace and runs your normal `cargo test`.
  - OxideSwarm ships as one self-contained binary with zero external database, Kubernetes cluster, or hosted SaaS dependency.
- **When to pick Bazel + BuildBuddy:** You need strict hermeticity, fine-grained action-level parallelism, organization-wide shared remote caching, or a managed/enterprise RBE service.

---

## 4. `cargo-remote` and `ssh` + `rsync`

- **Official docs (read 2026-12-15):** [sgeisler/cargo-remote](https://github.com/sgeisler/cargo-remote) and the pure-Rust SSH fork [portlandhodl/cargo-remote](https://github.com/portlandhodl/cargo-remote).
- **What `cargo-remote` and `ssh` + `rsync` do better:**
  - Almost zero remote setup: any machine already reachable over SSH with a shell, `tar`/`rsync`, and `cargo` works immediately using your existing `~/.ssh/config` and `ssh-agent` keys — no daemon to run on the remote host.
  - Copies built target artifacts back to the local `target/` directory transparently for single-host Rust offloading.
- **Where OxideSwarm differs:**
  - OxideSwarm works across Windows, macOS, and Linux without requiring an SSH server or port forwarding (using LAN pairing codes `invite --code` / `join --code` or NAT-traversing iroh QUIC `--p2p`), schedules across multiple machines (`--matrix`, `oxideswarm shard`, placement by `os`/`arch`/`gpu`/`tool`), confines tasks under OS isolation (`--isolation fs`), and exposes a structured MCP server (`oxideswarm mcp`) with contributor pause/resource controls.
  - Trade-off: OxideSwarm requires running its master and worker processes on your machines instead of relying on an existing `sshd`.
- **When to pick `cargo-remote` or `ssh` + `rsync`:** You have one dedicated Linux or macOS build box already set up with SSH and only want to run `cargo` on that single machine.

---

## 5. Remote Compilation Helper (RCH)

- **Official docs (read 2026-12-22):** [Dicklesworthstone/remote_compilation_helper](https://github.com/Dicklesworthstone/remote_compilation_helper) (README).
- **What RCH does better, according to its README:**
  - It runs as a Claude Code `PreToolUse` hook that recognizes build-like commands and runs them on remote workers, returning output and artifacts as if they ran locally. The agent does not have to choose a tool.
  - It recognizes commands for Rust, Bun/TypeScript, Go, C/C++, `make`/CMake/Ninja/Meson and Nix.
  - It fails open: if remote execution is not safe or possible, the command runs locally, unless remote execution was required.
- **Where OxideSwarm differs:**
  - OxideSwarm offers MCP tools and CLI commands that an agent or a person has to call; it does not rewrite the agent's commands.
  - RCH reaches its workers over SSH and moves files with `rsync` (`tar` for results from Windows workers). OxideSwarm uses its own master and worker processes, with pairing codes and NAT traversal (`--p2p`), and needs no SSH server.
  - The RCH README describes Windows workers, and lists Linux x86-64, Linux ARM64 and macOS ARM64 as its default core release targets. OxideSwarm releases client, master and worker for Windows as well as macOS and Linux.
- **When to pick RCH:** Many coding agents on a Linux or macOS machine saturate its CPU, you have SSH access to other machines, and you want offloading without changing how the agents work.

---

## 6. Imbue Offload

- **Official docs (read 2026-12-22):** [imbue.com/product/offload](https://imbue.com/product/offload) (product page).
- **What Offload does better, according to its page:**
  - It spreads an existing test suite over 200+ isolated cloud sandboxes on Modal, with one TOML file in the repository and no test rewrites, for pytest, cargo-nextest, vitest or a custom runner.
  - It schedules by longest processing time first and retries failed tests, marking a test that passes on retry as flaky.
- **Where OxideSwarm differs:**
  - OxideSwarm runs on machines you own, so there is no per-second cloud bill and the code stays on your machines. It has far fewer slots than a cloud service.
  - `oxideswarm shard` passes a shard index and count to your own command and merges JUnit XML; it does not read the test list itself or retry single flaky tests.
  - OxideSwarm also runs builds and other commands, not only test suites.
- **When to pick Offload:** Your test suite is the wait, it splits well, and sending the code to a cloud provider is acceptable.

---

## 7. Ray and Dask (`dask.distributed`)

- **Official docs (read 2026-12-15):** [docs.ray.io](https://docs.ray.io/) (including [Ray Clusters Quickstart](https://docs.ray.io/en/latest/cluster/getting-started.html)), [distributed.dask.org](https://distributed.dask.org/), and [Dask Deployment Guide](https://docs.dask.org/en/stable/deploying.html).
- **What Ray and Dask do better:**
  - Rich Python-native programming models: Ray provides stateless Tasks (`@ray.remote`), stateful Actors, a distributed object store, and AI libraries (Ray Data, Train, Tune, Serve); Dask provides parallel NumPy/Pandas DataFrames/Arrays, task graphs (`dask.delayed`), and `concurrent.futures`-style Futures with peer-to-peer worker data sharing.
  - Mature integrations with Kubernetes (KubeRay / KubeCluster), cloud autoscalers (AWS/GCP/Azure), and HPC schedulers (SLURM/PBS).
- **Where OxideSwarm differs:**
  - OxideSwarm is language-agnostic and process-oriented (a single Rust binary with no Python runtime requirement on cluster nodes), designed for CLI builds, cross-OS test matrices, content-addressed file staging, OS sandboxing (`--isolation fs`), and coding-agent MCP workflows rather than in-memory Python object graphs or distributed ML training.
- **When to pick Ray or Dask:** You are scaling Python numerical computing, Pandas/NumPy pipelines, hyperparameter sweeps, or distributed ML training/serving.

---

## 8. HTCondor and HashiCorp Nomad

- **Official docs (read 2026-12-15):** [HTCondor Manual](https://htcondor.readthedocs.io/) and [HashiCorp Nomad Documentation](https://developer.hashicorp.com/nomad/docs).
- **What HTCondor and Nomad do better:**
  - **HTCondor:** Decades of High-Throughput Computing (HTC) maturity for university and research pools, expressive ClassAd matchmaking, massive batch job queues, checkpointing ecosystems, and multi-user accounting.
  - **HashiCorp Nomad:** Enterprise-grade single-binary orchestrator for long-running services, containers, legacy apps, and batch jobs via HCL jobspecs across multi-region on-prem, cloud, and edge fleets with mature ACLs, Consul/Vault integration, and rolling deployments.
- **Where OxideSwarm differs:**
  - OxideSwarm targets zero-config personal and small-team developer grids (no HCL jobspecs, Consul/Vault, or admin pool setup): spoken LAN pairing codes, built-in P2P NAT traversal (`--p2p`), persistent developer workspaces that sync a local project directory with BLAKE3 deduplication, contributor desktop controls (pause/resume, hours, battery and CPU limits), and first-class MCP tools for coding agents.
  - OxideSwarm does **not** manage long-running production microservices, service discovery, or enterprise multi-tenant clusters.
- **When to pick HTCondor or Nomad:** You are operating institutional research clusters (HTCondor) or deploying production services, containers, and multi-team infrastructure (Nomad).

---

## 9. BOINC

- **Official docs (read 2026-12-15):** [boinc.berkeley.edu](https://boinc.berkeley.edu/), [BOINC User Manual](https://boinc.berkeley.edu/wiki/User_manual), and [github.com/BOINC/boinc](https://github.com/BOINC/boinc).
- **What BOINC does better:**
  - Proven public volunteer-computing platform built at UC Berkeley for recruiting millions of untrusted consumer PCs and mobile devices to run signed, project-specific scientific applications (astrophysics, molecular biology, climate science) with credit systems and massive asynchronous scale.
- **Where OxideSwarm differs:**
  - OxideSwarm is designed for **your own** enrolled machines (authenticated via OXS-AUTH v3 invites or a shared cluster secret) running interactive developer builds, tests, and ad-hoc commands rather than public volunteer campaigns running pre-packaged scientific apps.
- **When to pick BOINC:** You are running a public citizen-science project that needs to distribute signed scientific workunits to untrusted volunteers across the internet.
