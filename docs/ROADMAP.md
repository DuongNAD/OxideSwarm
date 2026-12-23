# Roadmap

Status: Accepted. The owner accepted decisions Q1 to Q5 on 2026-11-07, Q6 and Q7 on 2026-11-08, and
Q8 to Q12 (Phases F and G) and Q13 (ecosystem model A) on 2026-11-09, Q27 to Q29 (the charter of
design 0057) on 2026-11-10, and Q37 (the owner runs the study of first use of design 0059),
Q40 (a trial comes before any build item of design 0061) and Q44 (model weights go into the
memory of another machine with no file written there first, design 0062) on 2026-11-11, and
Q48 (two directions are followed in parallel, design 0063) on 2026-11-12, and Q80 (a stability
release before `0.5.0`), Q81 (`0.6.0` carries bet A of design 0056), Q82 (the ten exit checks of
design 0088 are what "finished" means) and Q83 (bet A may start before `0.5.0` ships) on 2026-11-17,
and Q94 to Q97 (the road to a shared research grid, design 0094; Q96 closes Q14 and Q43) on
2026-11-19, and Q101 (`0.5.0` carries coding agents and machines on one project, with protocol 11;
language model serving moves to `0.6.0`) on 2026-11-26.
Created: 2026-11-07    Updated: 2026-12-22

This document sets the direction of OxideSwarm after the completion backlog. It states what the
project is for, the order of the work, and what waits. Item IDs refer to [BACKLOG.md](BACKLOG.md)
and to the design records. The status of each item lives in the BACKLOG Index, not here.

## Ultimate goal: a shared research grid

The owner's ultimate goal, stated on 2026-11-19, is that the people who use OxideSwarm pool their
machines to research one problem together, as volunteer computing projects do. Coding agents on one
owner's machines (Q1) are the first step on that road, and they stay the purpose that "finished" is
measured against (Q82). [Design 0094](design/0094-road-to-a-shared-research-grid.md) (Accepted,
Q94 to Q97 decided on 2026-11-19) lays out the road as research campaigns that people join, in four
stages with an exit check each; its Stage 1 is Phase 19 of [BACKLOG.md](BACKLOG.md).

## Summary

- Today one master on a trusted network runs command tasks on macOS, Windows and Linux workers.
  An Android worker builds and passes host-side tests but has not run on a device (AND-1). Transport is authenticated and encrypted, files move as content-addressed blobs, and an
  MCP server lets coding agents submit work.
- Purpose: **a coding agent runs builds and tests on the machines its owner already has.**
  Work that serves this purpose goes first.
- Position: one binary per machine turns the macOS, Windows, Linux and Android machines that one
  owner already has into a backend for coding agents, over encrypted P2P links. The research of
  2026-11-08 (below) supports this position. It adds a one-command join, link reporting, published
  benchmarks and a result cache.
- Order: close the open foundations, make the master durable and tasks isolated, build persistent
  agent workspaces, then ship a release. These four phases, A to D, are the core.
- Later work starts after the core: the launch, Phase E and the table of what waits. Android, master
  failover, 3D, language model inference and distributed training are later work.
- Ambition (Draft, 2026-11-09): grow from one owner's machines to a grid that a team or a community
  runs at scale, with many workers, many submitters and standard tools around it. Phase F (scale
  out) and Phase G (product and ecosystem) carry this work. They follow the core, and the
  architecture is in [design 0050](design/0050-scale-out-architecture.md).
- Long-term goal (Draft, 2026-11-10): an open compute network where anyone can offer and use idle
  compute, safely and with checkable results. Phase H carries it, and the architecture is in
  [design 0054](design/0054-open-compute-network.md). Since 2026-11-19
  [design 0094](design/0094-road-to-a-shared-research-grid.md) (Accepted) orders Phase H as the
  road to a shared research grid.
- Frontier program (Draft, 2026-11-10): what a person outside the project would switch to
  OxideSwarm for. Tasks become portable, movable and checkable, through bets A to E. Each bet
  starts with a spike that can end it and finishes with a recorded run on real machines. The plan
  is in [design 0056](design/0056-frontier-program.md), and decisions Q19 to Q26 and Q30 are open.
- Lasting value (Draft, 2026-11-10): why anyone should trust the grid, build on it, cite it and
  find it alive after its founder. Fuzzing, deterministic simulation, a written specification with
  a second decoder, citable releases, and a release without the owner. The plan is in
  [design 0058](design/0058-lasting-value.md). Its first four items are in the backlog, and
  decisions Q31 and Q33 to Q35 are open.
- First users (Draft, 2026-11-10): who gains what from the grid today, and the order of work that
  serves them. The first audience is a developer with a coding agent and machines on more than one
  operating system. A study of first use comes before more is built. The plan is in
  [design 0059](design/0059-first-users.md). The owner accepted Q37 on 2026-11-11 and runs the
  first round of that study. Q36, Q38 and Q39 are open.
- A first application for the model track (Draft, 2026-11-11): LIVA, the owner's desktop
  assistant. A trial comes first (Q40, decided), then a client tunnel to a model server, usage
  records and a balance per member, all proposals. The plan is in
  [design 0061](design/0061-first-application-model-tunnel.md). Q41 was decided on 2026-11-24, Q43 on
  2026-11-19 (Q96); Q42 is open.
- Model weights into the memory of another machine (Draft, 2026-11-11): a worker that holds no
  model file runs a model whose file is on another machine, with no copy written to its disk
  first (Q44, decided). Four spikes come first (R15 to R18). A model server that takes its
  tensors from a stream, and the rule that the head of a split model runs on a worker, are
  proposals. The plan is in [design 0062](design/0062-model-weights-into-remote-memory.md).
  Q45 to Q47 are open.
- Two directions in parallel (Draft, 2026-11-12): compute for coding agents, which is bet A
  of design 0056, and a study kit for a class (Q48, decided). Each gets one trial that needs
  nothing built (APP-2, APP-3). The owner's simulation project, Anima Engine, is read as a
  first workload of the owner's own (APP-4). The plan is in
  [design 0063](design/0063-two-directions-in-parallel.md). Q49, Q50, Q52 and Q53 are open.
- Research of 2026-11-13 and the route that follows (Draft, 2026-11-13): what five research
  documents found, which statements were checked, and the order of work that follows. Two
  spikes come first: a GPU inside the sandbox (R20) and a reading of Mesh-LLM (R21). The
  plan is in [design 0064](design/0064-research-of-2026-11-13-and-route.md). Q54 to Q56 are
  open.
- Tests for large transfers and long runs (Partial, 2026-11-19): a harness that moves files of 1 to
  8 GiB and large trees between machines, and a 24-hour run under load and faults. It comes after
  0.2.0 and before the model items of design 0062. The plan is in
  [design 0065](design/0065-large-transfer-and-long-run-tests.md), with items TEST-24 to TEST-26.
  Q57 to Q59 were decided by the owner on 2026-11-19; TEST-24 step 1 (harness and loopback record) is in pull request 374.
- Releases (2026-12-23): `0.3.0` and `0.4.0` (an upgrade without stopping the whole cluster) are
  released, `0.4.1` fixes the two defects the Windows smoke test of `0.4.0` found, `0.4.2` adds
  `submit --verify` (VERIFY-1, VERIFY-2) with stability fixes, `0.4.3` closes every lane of a
  revoked member (ENROLL-1c), `0.4.4` fixes the Windows USB kit (BUG-29 to BUG-32) and hardens the
  Windows workspace root (SEC-17), `0.4.5` fixes the USB kit update on Windows (BUG-38), the macOS
  RAM reading (BUG-37) and the macOS spawn stall (BUG-35), with the test campaign of TEST-57 to TEST-99
  (TEST-70 to TEST-72, TEST-75 and TEST-76 did not land), `0.4.6` is the stability release: the exit
  check of Q80 as revised by Q103 holds, with BUG-40 and BUG-41 and the test items TEST-86 to TEST-102,
  `0.4.7` adds the Windows USB kit developer toolset (TOOL-1, TOOL-3 to TOOL-5) and contributor controls
  (NET-9a and NET-9b) with no wire change (released on 2026-12-04), `0.4.8` adds the shared team plan,
  path leases, and verify gate (TEAM-1 to TEAM-5), native Cargo `--build-once` workspace sharding (AX-2),
  usable VRAM scheduling (FEAT-9b), contributor tray apps (TRAY-1, TRAY-2, TRAY-4, BUG-51), USB external-bus
  detection (USB-1), MCP custom relay support (LINK-1), BUG-44/BUG-46/BUG-48, CI-2, the TEST-25 24 h Windows
  loopback soak record (#611), and D6/E5 safety and reliability hardening (#528 to #610) with no wire change
  (released on 2026-12-07, tag `v0.4.8` on `93664f53`), `0.4.9` opens the protocol 11 train (`#386`,
  `BUG-22`, one-version window with `0.4.0`–`0.4.8`) and master store format `5` (`#596` `ENROLL-1c` step 2,
  backward-compatible read of `1..=4`) alongside verified remote updates (`UPD-1a`–`UPD-1c`),
  cross-platform worker sleep resilience and Windows keep-awake (`PWR-1`–`PWR-4`), tray first-run join (`TRAY-2`/`TRAY-3`),
  tiered macOS PR CI (`CI-3`), `BUG-45`/`BUG-47`/`BUG-49`/`BUG-50`/`BUG-52`/`BUG-53`/`BUG-54`, the `serde_json` security update (`RUSTSEC-2026-0649`/`0650`), and security/coverage/guide PRs `#652`–`#665` (released on 2026-12-08, tag `v0.4.9` on `ae9d0526`), and `0.4.10` adds offline Ed25519 release signing (`Q109`/`Q111`, `#651`), MCP `2026-07-28` tasks (`AX-3a`) with `Q55` `wait_ms` (`#691`) and MCP tool annotations (`#684`), macOS/Linux worker keep-awake (`PWR-4`, `#650`), MSRV `1.96` (`Q119`, `#683`), shared `fs_safety` (`P1.4`, `#687`/`#692`), ten security and isolation fixes (`BUG-55`, `BUG-57`, `BUG-58`, `BUG-60`, `BUG-61`, `BUG-66`–`BUG-68`, `BUG-71`, `BUG-72`) plus `BUG-56`, twelve CI stability fixes (`TEST-114`–`TEST-117`, `TEST-119`, `TEST-123`–`TEST-129`), and thirteen security mutation/error-path test suites (`#666`–`#681`) with no wire change (released on 2026-12-14, tag `v0.4.10` on `b7ecdc02`), and `0.4.11` adds the six `MA4` network libFuzzer targets (`#693`), the `ecdsa 0.17.1` `RUSTSEC-2026-0675` security update (`#725`), and security/path hardening and stability fixes (`BUG-106`, `BUG-117`, `BUG-121`, `BUG-122`, `BUG-135`–`BUG-137`, `TEST-118`, `TEST-121`, plus the `2026-12-15` drain wave) with no wire change (released on 2026-12-15, tag `v0.4.11` on `1ff2402e`).
  `0.5.0` carries the protocol 12 items for coding agents and machines working on one project, `AX-3b` (live output, `#516`) and `CACHE-1` (action cache, `#412`) of design 0056 (Q101, Q117, Q118; `TEAM-6`/`TEAM-7` parked), on the protocol 12 train of `#668` (window `11..=12`, store format 6), and was released on 2026-12-21 (pull request 779, tag `v0.5.0` on `49796ded`, Q108 3/3 green, `SHA256SUMS.sig` signed offline, inside the 48 h deadline of design 0076 D1). `0.5.1` (prepared on 2026-12-23, not tagged yet) carries bug fixes, the USB kit update fixes and shorter guides, with no wire or store format change. `0.6.0`, language model serving across machines, is Design only. The
  table is in [Releases](#releases).
- What finished means (Accepted, 2026-11-17): an evaluation on ten criteria, a stop line, and one
  exit check per criterion. The project is finished when the ten checks hold (Q82). Scale out, the
  ecosystem, the open network, language models, the Android app and 3D are outside the line. On
  2026-12-23 seven of the ten checks hold. E5 (a second network), E9 (a second person cuts a release)
  and E10 (the study of first use) wait for the owner. The plan is in
  [design 0088](design/0088-evaluation-of-2026-11-17-and-what-finished-means.md). The items of bet
  A may start before release `0.5.0` ships (Q83).
- Shared coordination state for agents (Implemented, 2026-11-17): id claims on the hub so that two agents
  never take the same design number, Q id, phase or item id; changed files on the activity record
  with an overlap check; and one shared place for process lessons. No new service. The plan is in
  [design 0087](design/0087-shared-coordination-state.md), with items COORD-1 to COORD-3. Q84 to
  Q86 were decided at the recommended defaults; all three items are done (pull requests 294 and 295).

- Anima Engine as the first workload (Accepted, 2026-11-17): the owner's simulation project runs sweeps
  of independent trials that each end in a checksum, and a heavy Rust build. A trial on two machines
  (APP-4), a way to run a task again on other workers and compare its outputs (VERIFY-1), AX-1 and AX-2
  with Anima Engine as their first user (Q88), and a guide (APP-5). The plan is in
  [design 0089](design/0089-anima-engine-first-workload.md).
- After `0.5.0` (Draft, 2026-12-22): land what is finished, measure the main promise, watch three to
  five people use the grid, then ship a small `0.5.x`. The plan is in
  [design 0125](design/0125-plan-after-0-5-0.md). Q121 to Q124 are open and are asked there.

## Where the project stands

Release `0.4.8` was released on 2026-12-07 (pull request 536, tag `v0.4.8` on `93664f53`, protocol 10, store format 4, no wire change; Q108 3/3 green) following `0.4.7` on 2026-12-04 (tag `v0.4.7` on `41703331`) and `0.4.6` on 2026-11-28 (Q80/Q103), shipping the multi-agent coordination layer (`TEAM-1` to `TEAM-5` and `.oxideswarm/plan.toml`), native Cargo `--build-once` workspace sharding (`AX-2`), usable VRAM scheduling (`FEAT-9b`), contributor tray apps (`TRAY-1`, `TRAY-2`, `TRAY-4`, `BUG-51`), Windows USB external-bus detection (`USB-1`), MCP custom relay support (`LINK-1`), `BUG-44`, `BUG-46`, `BUG-48`, `CI-2`, `D6`/`E5` hardening, and `TEST-25` (24 h Windows loopback soak)/`TEST-104`/`TEST-106`/`TEST-108`. Release `0.4.9` was released on 2026-12-08 (pull request 648, tag `v0.4.9` on `ae9d0526`, protocol 11: `PROTOCOL_VERSION_CURRENT = 11`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 10`, master store format 5 — `STORE_FORMAT_VERSION = 5`, reads `1..=4`, rollback to `<= 0.4.8` requires a pre-upgrade `--state-dir` backup — master-first rolling upgrade from `0.4.8`; Q108 3/3 green and R6 cross-machine mixed-version smoke passed), shipping the Protocol 11 train (`#386`, `BUG-22`), revoked-member submitted task cancellation (`ENROLL-1c` step 2, `#596`), verified remote updates (`UPD-1a`–`UPD-1c`), cross-platform worker sleep resilience and Windows keep-awake (`PWR-1`–`PWR-4`, `#645`; macOS/Linux `PWR-4` landed after the tag in `#650`), contributor tray first-run cluster join (`TRAY-2`/`TRAY-3`), tiered macOS PR checks (`CI-3`, `#647`), `BUG-45`/`BUG-47`/`BUG-49`/`BUG-50`/`BUG-52`/`BUG-53`/`BUG-54`/`D6` fixes (`#649`, `#663`), the `serde_json` `RUSTSEC-2026-0649`/`0650` bump (`#646`), security mutation, Windows isolation, CLI, and master coverage suites (`TEST-110`, `TEST-111` `#655`, `TEST-112` `#659`, `TEST-113` `#645`, `#654`, `#656`–`#658`, `#660`, `#662`, `#664`, `#665`), and `TRIAL-1`/`FLAG-1`/`N12`/design/benchmark records (`#652`, `#653`, `#661`). Release `0.4.10` was released on 2026-12-14 (pull request 716, tag `v0.4.10` on `b7ecdc02`, no wire change: protocol 11, store format 5, mixes freely with `0.4.9`; MSRV `1.96`, `45` merged pull requests since `v0.4.9`; Q108 3/3 green, offline Ed25519 signed `SHA256SUMS.sig`, 3-machine `R6` rolling upgrade `493/493` PASS, and 8-hour 3-machine LAN soak `8,274/8,274` PASS), shipping offline Ed25519 release signing (`UPD-1`/`N4`, `Q109`/`Q111`, `#651`), MCP `2026-07-28` tasks & `Q55` `wait_ms` (`AX-3a`, `#691`, design `0109` `#440`) and tool annotations (`#684`), macOS/Linux worker keep-awake and power-source probes (`PWR-4`, `#650`), Phase-0 decisions (`Q116`–`Q120`, `#683`), shared `fs_safety::is_link_or_reparse` (`P1.4`, `#687`/`#692`), security and isolation fixes (`BUG-55` `#694`, `BUG-57` `#686`, `BUG-58` `#689`, `BUG-60` `#696`, `BUG-61` `#697`, `BUG-66` `#703`, `BUG-67` `#702`, `BUG-68` `#701`, `BUG-71` `#698`, `BUG-72` `#700`, plus `BUG-56` `#685`), CI reliability fixes (`TEST-114`–`TEST-117`, `TEST-119`, `TEST-123`–`TEST-129`), security mutation/error-path suites (`#666`, `#667`, `#671`–`#673`, `#675`–`#681`), and guide/backlog syncs (`#688`, `#699`). Release `0.4.11` was released on 2026-12-15 (tag `v0.4.11` on `1ff2402e`; no wire change: protocol 11, store format 5, mixes freely with `0.4.9` and `0.4.10`; MSRV `1.96`), shipping the six `MA4` network libFuzzer targets (`#693`), `ecdsa 0.17.1` (`RUSTSEC-2026-0675`, `#725`), and the `2026-12-15` security/path-hardening and stability wave. Release `0.5.0` was released on 2026-12-21 (tag `v0.5.0` on `49796ded`, protocol 12, store format 6) with live output and the action cache. Release `0.5.1` is prepared (bug fixes, no wire or store format change, mixes freely with `0.5.0`) and waits for the owner's merge and tag (earlier snapshot: `master` `e25d0ce` on 2026-11-17, release 0.3.0 plus protocol 10 with the extension slot of PROTO-3 and one-version window of PROTO-4). This is the only roadmap of the project (DOC-10). [BACKLOG.md](BACKLOG.md) holds the items and their status, and section 5 of `PROJECT.md` links here.

### What works

| Area | What the code does | Code |
|---|---|---|
| Scheduling | Task state machine with retries, placement by OS, architecture, worker and tag, GPU gating, host CPU backpressure, requeue when a worker is lost. Speed-aware placement (SCHED-4a, SCHED-4b), a bitset worker index, fair share per submitter and cold results on disk (SCALE-2). Measured with 100 to 1000 simulated workers (SCALE-1) | `crates/master/src/queue.rs`, `crates/master/src/scheduler.rs`, `crates/master/src/speed.rs`, `crates/master/src/worker_index.rs`, `crates/master/src/fair_share.rs`, `crates/core/src/placement.rs`, [benchmarks](../benchmarks/grid/README.md) |
| Trust and transport | Cluster-secret handshake on TCP and iroh QUIC. ChaCha20-Poly1305 records on authenticated TCP. Per-machine keys (Noise `IK`, `master --auth secret\|members\|both`), invites, approval and `members revoke` closing every lane and cancelling submitted tasks (ENROLL-1a, ENROLL-1b, ENROLL-1c, ENROLL-1d) | `crates/core/src/cluster_auth.rs`, `crates/core/src/noise_auth.rs`, `crates/core/src/transport.rs`, `crates/master/src/members.rs` |
| Adding a machine | One join token (`secret join-token`, `join`), an invite, a spoken short code on a LAN (`invite --code`, SPAKE2) or an encrypted USB setup kit (`usb create`, `join --invite-file`) | `crates/cli/src/join.rs`, `crates/cli/src/pair.rs`, `crates/cli/src/usb_kit.rs`, `packaging/usb/` |
| Discovery | UDP beacon on a LAN, an authenticated HTTP probe, and a keyed rendezvous registry (`oxideswarm rendezvous`) for masters on other subnets. `master --discovery-port` moves the beacon or turns it off (CLI-2) | `crates/core/src/discovery.rs`, `crates/master/src/rendezvous.rs`, designs 0066 and 0084 |
| Files | Files and directories in, glob patterns out, as BLAKE3 blobs. A blob the other side has is not sent again | `crates/core/src/blob.rs`, `crates/master/src/blob_store.rs`, `crates/worker/src/blob_cache.rs` |
| Containment | After `kill -9` of a worker, a supervisor per task group kills the task's processes within 5 s on Linux and macOS. Windows uses a Job Object | `crates/worker/src/process_tree.rs`, `tests/cli_worker_signals_e2e.rs` |
| Agents | `oxideswarm mcp` with the tools `status`, `workers`, `submit`, `task_result`, `cancel`, `doctor` and `workspaces`, wait deadlines, cancellation and head-and-tail output | `crates/cli/src/mcp.rs` |
| Durability | `master --state-dir` keeps queued, running and finished tasks in a journal and replays it at start. A worker keeps its tasks across a short disconnect, and the master adopts them again (`ResumeSession`) | `crates/master/src/store.rs`, `crates/master/src/session.rs`, `tests/master_restart_recovery.rs` |
| Upgrades | A master at protocol 11 serves workers and clients at protocol 10, so a cluster is upgraded master first and then one machine at a time. An older peer is refused with a version error, and a master at protocol 10 refuses a peer at protocol 11. Optional task fields travel in an extension slot and need no new minimum version. A CI job runs the newest release against the build of each pull request | `crates/core/src/protocol.rs`, `crates/core/src/task/extension.rs`, `scripts/release_skew.py`, designs 0082 and 0083 |
| Isolation | `--isolation off\|fs\|fs+net` on macOS (`sandbox-exec`, Mach lookups denied by default since SEC-12), Linux (Landlock, seccomp, namespaces) and Windows (AppContainer, with `cargo` and workspaces on a worker that is not elevated, FEAT-3d). A task reads neither `cluster.secret` nor other sandboxes. `--isolation-read-dir` lets a task read a runtime outside its sandbox, such as CUDA or a Python environment (FEAT-3e) | `crates/worker/src/isolation.rs`, designs 0033 and 0074 |
| Workspaces | `submit --workspace` and the MCP `workspace` field sync a source tree that follows `.gitignore` into a named workspace on a worker, which keeps `target/` between runs. Symbolic links inside the tree and empty directories travel too (W11). Clients reach a master over TCP or a P2P ticket | `crates/worker/src/workspace.rs`, `crates/cli/src/blobs.rs`, design 0039, [guide](guides/offload-cargo-test.md) |
| Operations | `oxideswarm doctor` (checks C1 to C8, link kind and blob throughput), the dashboard, Prometheus `GET /metrics` and OTLP trace export (`--features otel`), launchers and service installers | `crates/cli/src/doctor.rs`, `crates/master/src/web_ui.rs`, `crates/master/src/metrics.rs`, `crates/master/src/otel.rs`, `switch_role.sh`, `windows/oxctl.ps1`, `packaging/` |
| Checks | CI runs rustfmt, clippy, unit tests, the full workspace suite, the launcher tests and the Python suites on Linux, macOS and Windows, and checks that the Android bridge compiles (AND-5). Every job except `release skew`, `fuzz` and `p2p wan relay` is a required check on `master`. A changed wire layout fails CI without a protocol version bump. Twenty-one fuzz targets run in CI (LV-1, LV-18, pull request 693 and the targets after it), and a size check caps the Rust source files (MAINT-1) | `.github/workflows/ci.yml`, `crates/core/src/wire_layout_tests.rs`, `fuzz/`, `scripts/rust-file-size-allowlist.txt` |

### What is missing

Each row is a limit a user meets today, and the item that removes it.

| Limit | Effect | Item |
|---|---|---|
| There is one master and no failover | The master is a single point of failure. `--state-dir` makes a restart lossless, but a person restarts it | SCALE-4 (Q9). FEAT-6 only refuses the claim message (D1) |
| Delivery is at least once | A task can run twice after a worker is lost. A master with `--state-dir` and a worker that resumes shrink the window | FEAT-1, FEAT-2 |
| Only the hash branch of the built-in test task resumes from a checkpoint | Every other task restarts from the beginning after a worker loss | FEAT-5 |
| No run across two real networks is recorded | NAT traversal, the relay path and the USB kit on another network are tested on one network only | LINK-1, USB-1c, ENROLL-1, TEST-24 |
| Compatibility spans one protocol version | A peer more than one protocol version behind the master is refused until it is upgraded, and a rollback of the master needs the copy of `--state-dir` taken before the upgrade | By design ([design 0083](design/0083-one-version-window.md)). PROTO-5 keeps a test against the release one protocol back |
| The Android app does not compile | There is no Android worker app to install; phones join through Termux. The bridge library compiles in CI (AND-5, pull request 240) | AND-1 |
| GPU work is command tasks, with no user kernel | PyTorch, Blender and CUDA programs run as command tasks, with a guide ([guides/gpu-workloads.md](guides/gpu-workloads.md)), VRAM accounting (FEAT-9a) and a runtime allowlist under isolation (FEAT-3e). The built-in `GpuCompute` task is a benchmark (decision D6). No rule for a GPU inside the Linux sandbox is recorded, and the two-machine GPU run under `--isolation fs` is not recorded | FEAT-9, R20 (Linux) |
| No language model serving path | Nothing routes a prompt to a worker that holds a model, and no gateway exists | [design 0067](design/0067-multi-node-llm-serving-and-admission.md) (Design only; Q60 to Q63 decided on 2026-11-24) |

## Releases

The state on 2026-12-23. A release takes what is merged: a wire change ships within 48 hours of its
merge ([design 0076](design/0076-protocol-compatibility-and-release-train.md), D1), so a release
number does not fix its content in advance.

| Release | Content | State | What the next step waits for |
|---|---|---|---|
| `0.3.0` | SCALE-2, FEAT-9a, GPU command tasks under isolation (FEAT-3e) and the fixes of the audit of 2026-11-15 | Released on 2026-11-16 at protocol 9 (pull request 260) | Nothing |
| `0.4.0` | Upgrade a cluster without stopping all of it: protocol 10, the extension slot and the one-version window | Released on 2026-11-17 at protocol 10 (pull request 280; PROTO-1 to PROTO-4 in pull requests 272 and 274) | Nothing |
| `0.4.1` | BUG-23 (`oxctl.ps1` stops a master with Ctrl+C) and BUG-24 (a `--state-dir` without file permissions is refused), CI diagnostics (TEST-29) and test fixes (TEST-33, TEST-41) | Released on 2026-11-17, no wire change | Nothing |
| `0.4.2` | `submit --verify` on the same system by default (VERIFY-1, VERIFY-2, Q89), BUG-25 (a worker hands back a task when its sandbox base is unusable), BUG-26, the mesh hub fix of TEST-27, two worker recovery races (TEST-23, partial) and test fixes (TEST-42 to TEST-52) | Released on 2026-11-18, no wire change | Nothing |
| `0.4.3` | Revocation closes every connection lane of a member (ENROLL-1c), fuzz targets for every untrusted parser (LV-1, LV-18), SAFETY comments for every `unsafe` site (LV-4), BUG-27, BUG-28, the launcher start race (TEST-35) and test fixes (TEST-50 to TEST-54) | Released on 2026-11-18, no wire change | Nothing |
| `0.4.4` | The Windows USB kit: the folder menu, uninstall of older kits, the worker check, and `-Isolation fs` with `--workspaces` (BUG-29 to BUG-32); the Windows workspace root refuses junctions and symbolic links in every folder from home down and hard-linked marker or lock files (SEC-17); the run summary of `submit --wait` (ADOPT-2); build provenance for every archive (LV-5); `ox-mode dev cluster` on OS-picked ports (TEST-52) and test fixes (TEST-29, TEST-31, TEST-55, TEST-56) | Released on 2026-11-19, no wire change | Nothing |
| `0.4.5` | The Windows USB kit update replaces a running worker's binary and the uninstall prompt names the folder (BUG-38); macOS available RAM read correctly with `sysinfo` 0.38 and `doctor` probes without a RAM floor (BUG-37); macOS task spawns serialised (BUG-35) and the worker supervisor fixes BUG-33 and BUG-34; the printed Windows `icacls` remedy (BUG-39); Windows tasks without console windows (TEST-88); install scripts (ADOPT-3); client-side `submit --matrix` and `shard` (AX-1, AX-2 Partial), process-task checkpoints (FEAT-5), Agent Mesh verified delivery (MESH-2, MESH-3), 3D routing (3D-2, 3D-3); endurance harness and records (TEST-24 to TEST-26) and test fixes (TEST-57 to TEST-99; TEST-70 to TEST-72, TEST-75 and TEST-76 did not land) | Released on 2026-11-25, no wire change | Nothing |
| `0.4.6` | Stability, the second goal of Phase 12 of [BACKLOG.md](BACKLOG.md): the open test items (TEST-86, TEST-90, TEST-93, TEST-95, TEST-100, TEST-101), TEST-26 green, BUG-40 and BUG-41 | Released on 2026-11-28 at protocol 10 (release pull request; no wire change, store format 4) | Nothing |
| `0.4.7` | Machines set up from a USB kit take every task kind, and their owners control them: the developer toolset of [design 0110](design/0110-tools-on-kit-machines.md) (TOOL-1, TOOL-3, TOOL-4, TOOL-5) and the contributor controls of [design 0113](design/0113-contributor-controls.md) (pull request 472) (NET-9a, NET-9b); `BUG-36`, `BUG-42`, `BUG-43`, `TEST-105`, and the `TEST-25` soak record (Q103) | Released on 2026-12-04 at protocol 10 (pull request 519, tag `v0.4.7` on `41703331`; Q108 3/3 green, store format 4, no wire change) | Nothing |
| `0.4.8` | Several coding agents on one project without a wire change: TEAM-1 to TEAM-5 and `.oxideswarm/plan.toml` of [design 0111](design/0111-team-plan-leases-and-verify-gate.md), native Cargo `--build-once` (`AX-2` `#584`), `FEAT-9b` usable VRAM (macOS Metal `#512` and Windows DXGI `#514`), contributor tray apps (`TRAY-1`/`TRAY-4` `#494`, `TRAY-2` macOS menu-bar `#535`, `BUG-51` `#587`), `USB-1` external-bus check (`#541`), `LINK-1` MCP custom relay (`#548`), `BUG-44` (`#526`), `BUG-46` (`#553`), `BUG-48` (`#585`), `CI-2` (`#540`), `TEST-104`/`TEST-106`/`TEST-108` + `TEST-25` 24 h Windows soak (`#611`), `D6` & E5 safety/reliability hardening (`#528`–`#610`), and `ADOPT-4`/`D5`/`H3`/`LV-5`/`LV-14`/`LV-15` docs (`#588`, `#590` et al.) | Released on 2026-12-07 at protocol 10 (pull request 536, tag `v0.4.8` on `93664f53`; Q108 3/3 green, store format 4, no wire change) | Nothing |
| `0.4.9` | Protocol 11 train and `BUG-22` cancelled-task reporting ([design 0098](design/0098-protocol-11-train.md), `#386`), revoked-member submitted task cancellation (`ENROLL-1c` step 2 `#596`, `STORE_FORMAT_VERSION = 5`, [design 0051](design/0051-machine-identity-and-invites.md)), verified remote update CLI, Windows locked-exe apply, and USB kit online-first fallback ([design 0118](design/0118-remote-update.md), `UPD-1a` `#623`, `UPD-1b` `#624`, `UPD-1c` `#622`), cross-platform worker sleep resilience and Windows keep-awake with tray toggle ([design 0121](design/0121-worker-sleep-resilience.md), `PWR-1` `#635`, `PWR-2` `#636`, `PWR-3` Windows `#637` and macOS/Linux `#644`, `PWR-4` Windows `#645`), tray first-run join (`TRAY-2`/`TRAY-3` `#594`, [design 0112](design/0112-tray-app-for-contributors.md)), tiered macOS PR CI (`CI-3` `#647`), fixes (`BUG-45` `#544`, `BUG-47` `#591`, `BUG-49` `#592`, `BUG-50` `#649`, `BUG-52` `#629`, `BUG-53` `#628`, `BUG-54` `#663`, `D6` `#530`), `serde_json` security update (`RUSTSEC-2026-0649`/`0650` `#646`), security mutation, Windows isolation, CLI, and master coverage suites (`TEST-110` `#633`, `TEST-111` `#655`, `TEST-112` `#659`, `#617`–`#643`, `#654`, `#656`–`#658`, `#660`, `#662`, `#664`, `#665`), and the one-week friend trial guide (`TRIAL-1`, [guides/friend-trial-049.md](guides/friend-trial-049.md), `#661`) plus `FLAG-1` (`#652`), `N12` (`#653`), and designs `0119`–`0122` | Released on 2026-12-08 at protocol 11 (tag `v0.4.9` on `ae9d0526`; `PROTOCOL_VERSION_CURRENT = 11`, `MIN_COMPATIBLE = 10`, store format 5 — reads `1..=4`, rollback to `<= 0.4.8` needs pre-upgrade `--state-dir` backup — master-first rolling upgrade from `0.4.8`) | Nothing |
| `0.4.10` | Offline Ed25519 release signing helper, pinned verifying key, and runbook (`UPD-1`/`N4`, `Q109`/`Q111`, `#651`), MCP `2026-07-28` tasks & `Q55` `wait_ms` (`AX-3a`, `#691`, [design 0109](design/0109-ax3-live-output-and-mcp-tasks.md) `#440`) and MCP tool annotations (`#684`), macOS and Linux worker keep-awake and power-source probes (`PWR-4`, `#650`, [design 0121](design/0121-worker-sleep-resilience.md)), MSRV `1.96` & Phase-0 decisions (`Q116`–`Q120`, `#683`), shared `fs_safety::is_link_or_reparse` (`P1.4`, `#687`, `#692`), security and isolation fixes (`BUG-55` `#694`, `BUG-57` `#686`, `BUG-58` `#689`, `BUG-60` `#696`, `BUG-61` `#697`, `BUG-66` `#703`, `BUG-67` `#702`, `BUG-68` `#701`, `BUG-71` `#698`, `BUG-72` `#700`, plus `BUG-56` `#685`), CI reliability fixes (`TEST-114`–`TEST-117`, `TEST-119`, `TEST-123`–`TEST-129`), security mutation/error-path test suites (`#666`, `#667`, `#671`–`#673`, `#675`–`#681`), and user-guide/backlog docs (`#688`, `#699`) | Released on 2026-12-14 at protocol 11 (pull request 716, tag `v0.4.10` on `b7ecdc02`; Q108 3/3 green, signed `SHA256SUMS.sig`, 3-machine `R6` rolling upgrade `493/493` and 8-hour LAN soak `8,274/8,274` PASS; store format 5, no wire change, MSRV `1.96`) | Nothing |
| `0.4.11` | Full `E4`/`MA4` network libFuzzer matrix (`#693`), `ecdsa 0.17.1` `RUSTSEC-2026-0675` advisory update (`#725`), `cli`/`agent_mesh`/`master` security & path hardening (`BUG-106`, `BUG-117`, `BUG-121`, `BUG-122`, `BUG-135`–`BUG-137`, plus `2026-12-15` drain wave), cross-platform CI stability (`TEST-118`, `TEST-121`), and release/study doc syncs (`#718` et al.) | Released on 2026-12-15 at protocol 11 (tag `v0.4.11` on `1ff2402e`; no wire change, store format 5, mixes freely with `0.4.9` and `0.4.10`; MSRV `1.96`) | Nothing |
| `0.5.0` | Coding agents and machines on one project (Q101, Q118): AX-3b (live output) and CACHE-1 of design 0056 on protocol 12 (Q117), after AX-1, AX-2, AX-3a and TEAM-1 to TEAM-5 of [design 0111](design/0111-team-plan-leases-and-verify-gate.md); TEAM-6 and TEAM-7 are parked (Q118). The toolset of [design 0110](design/0110-tools-on-kit-machines.md) (TOOL-1 to TOOL-5) and TEAM-1 to TEAM-5 need no wire change and shipped in `0.4.x` first | Released on 2026-12-21 at protocol 12 (pull request 779, tag `v0.5.0` on `49796ded`; store format 6, window `11..=12`, `0.4.0`–`0.4.8` peers refused). AX-3b (`#516`) and CACHE-1 (`#412`) merged on the protocol 12 train of `#668`. AX-1 and the client part of AX-2 shipped in `0.4.5`; `TOOL-1`, `TOOL-3` to `TOOL-5` shipped in `0.4.7`; `TEAM-1` to `TEAM-5` and native Cargo `AX-2` shipped in `0.4.8`; protocol 11 train landed in `0.4.9` (`#386`); `AX-3a` shipped in `0.4.10` (`#691`) | Done: release pull request 779 merged, Q108 3/3 green, owner tag `v0.5.0`, offline `SHA256SUMS.sig` signing (`Q111`), macOS archive smoke check; the Windows signed-update check (Step 5) is recorded on the hub |
| `0.5.1` | Bug fixes since `0.5.0` in the CLI, the MCP server, the master, the worker and the Windows sandbox (listed in `CHANGELOG.md`), the USB kit update fixes, faster restarts of Windows `--isolation fs` workers (`BUG-174`), five more fuzz targets, and shorter guides. It comes before step 4 of [design 0125](design/0125-plan-after-0-5-0.md), which still waits for step 3 | Prepared on 2026-12-23 at protocol 12 (no wire change, store format 6, mixes freely with `0.5.0`) | The owner's merge, tag `v0.5.1` and offline signature; before that a green CI run on `master` and the end of the 24 h Windows soak |
| `0.6.0` | Language model serving across machines ([design 0067](design/0067-multi-node-llm-serving-and-admission.md)) | Planned (Phase 18 entered the BACKLOG Index in PR 368 on 2026-11-24, all `Planned \| Out`) | `0.5.0`, and the steps under "Before 0.6.0 has items" |

The wave table of [design 0056](design/0056-frontier-program.md) (D8) planned other content for
`0.3.0` and `0.4.0`. Its order of waves stands, and its release numbers do not.

### Stability

Phase 12 has two goals. The first, the upgrade (`0.4.0`), merged on 2026-11-17. The second, a cluster and a test suite that run stably, **was reached in `v0.4.6` on 2026-11-28** under Q103 (`>= 3` days since the last failing push test and `>= 30` consecutive green push runs across Linux, macOS and Windows), with `TEST-103` and `TEST-104` tracked in [BACKLOG.md](BACKLOG.md) as open follow-ups from manual `workflow_dispatch` runs. Historical record from 2026-11-16 to 2026-11-17:

- On 2026-11-16 (UTC) `master` had 40 CI runs for pushes. 18 passed, 10 failed and 12 ended as
  cancelled, although the workflow never cancels a run for a push (`.github/workflows/ci.yml`,
  `concurrency`). No record states who or what cancelled them.
- Five of the ten failed runs had a failing test in `workspace tests`: four on `windows-latest` and
  one on `ubuntu-latest`. The other five had no failed job and one or two cancelled macOS jobs.
- `test_stress_high_volume_worker_churn` failed in three runs (`43899835358`, `43907656569`,
  `43975125182`). It is TEST-33.
- `test_reaper_accuracy_silent_worker_boundary_timing` in `tests/m2_challenger_2_stress.rs` (run
  `43944560507`, `windows-latest`) is TEST-42, and
  `test_dev_cluster_in_process_launch_then_stop_and_signal_failure_handling` in
  `tests/workflow_modes_test.rs` (run `43952618376`, `ubuntu-latest`) is TEST-43. The cancelled macOS
  jobs and the cancelled runs are CI-1: the job annotations say that no hosted macOS runner acquired
  the jobs, and that the owner's account cancelled the twelve runs.
- On 2026-11-17 `rv158_probe_result_during_master_shutdown_is_lost_and_task_reruns` ran a task twice in
  one round of twelve (pull request 282, run `44018512676`, `ubuntu-latest`). It is TEST-41.
- Also on 2026-11-17: the speed-aware batch test missed its 1.5x wall-clock cap (pull request 282, run
  `44021280672`, `ubuntu-latest`), TEST-44; and under CPU starvation on a Windows desktop two stress tests
  of `tests/m9_stress_challenge_1.rs` failed (agent-win, pull request 286), TEST-45 and TEST-46.
- The capability-detection handle-count test failed once on `windows-latest` (pull request 286, run
  `44027023301`). It is TEST-47.
- An Android bridge test failed once on `ubuntu-latest` (pull request 289, run `44050351817`). It is
  TEST-48.
- The Index holds the open work: TEST-23, TEST-29, TEST-32 and TEST-41 to TEST-48 (failures that are
  flaky or not explained; TEST-33 is fixed, pull request 289), TEST-24 to TEST-26 (large transfers and a
  24-hour run, [design 0065](design/0065-large-transfer-and-long-run-tests.md)), PROTO-5, SEC-16, BUG-22
  and BUG-25.
  TEST-27, TEST-29, TEST-31, TEST-35, TEST-41 and LV-1 are Partial.
- The Windows smoke test of `0.4.0` found BUG-23 and BUG-24; both are fixed on `master` after the
  release (pull requests 282 and 284): `windows/oxctl.ps1` now stops a master with Ctrl+C so its
  journal is compacted, and a master refuses a `--state-dir` on a file system without permissions
  (exFAT, FAT32) at its first start instead of starting once only. TEST-29 has CI diagnostics
  (pull request 283) and TEST-33 longer, self-describing waits (pull request 286); their causes are
  not known yet.

Release `0.4.0` ships the first goal. Its notes in pull request 280 describe the upgrade path and
make no statement about stability.

**Exit check (Q80, revised by Q103 on 2026-11-27 and Q108 on 2026-12-01):** every failing test above has an item, and each of
those items is Implemented with its loop of runs recorded; and `master` has at least three days since
its last run for a push in which a test failed, with at least 30 runs for pushes in a row, each with
every job on Linux, macOS and Windows green. Runs started by hand (`workflow_dispatch`) on the `master`
head may add to the loops of TEST-26 and TEST-86 but not to the 30 runs for pushes. The TEST-24 and
TEST-25 records move to `0.4.7`. Between later `0.4.x` releases (Q108, 2026-12-01), tag a release as
soon as the `master` head after its last merge has three runs in a row (push or `workflow_dispatch`)
with every job green on Linux, macOS and Windows, with no day count; a failing run resets the count
unless the failure already has an item and is recorded as a known flake on that item.

**Q103 window count (measured 2026-12-13 UTC):** The last `master` push CI run with a failing test was `48093692064` (`c765d07e`, 2026-12-08 15:27:02 UTC: `TEST-118` and `TEST-119`, both now claimed in [BACKLOG.md](BACKLOG.md)). Since then, `master` has **11 completed push runs with zero failing tests** — `48093706537` (green), `48093722707` (infra only: macOS runner not acquired), `48093739685` (infra only), `48093761592` (green), `48096813471` (infra only), `48096828659` (infra only), `48096845285` (infra only), followed by **4 consecutive all-green `master` push runs** with every Linux, macOS, and Windows job passing on attempt 1: `48108028988` (`002f0eff`, 2026-12-08 16:36Z), `48214957430` (`fe69ceef`, 2026-12-09 02:40Z), `48215002800` (`81890f50`, 2026-12-09 02:40Z), and `48215032596` (`0ffe38fd`, 2026-12-09 02:41Z). On 2026-12-13, five more `master` push runs finished green (`ee498e97`, `da039577`, `19338b1c`, `2c983d33`, `44c0ba01`), run `49088350199` (`08eaa33c`) hit a newly claimed Ubuntu `ETXTBSY` flake (`TEST-120`, `MA11` fix staged on `mac/ma11-update-etxtbsy-retry`), followed by three consecutive green `master` push runs: `49092460141` (`b52fc195`, `AX-3a` `#691`), `49099459366` (`86527321`, `WB4` `#688`), and `49104035744` (`093cfd3c`, `TEST-119` `#695`).

### Before 0.6.0 has items

Design 0067 is research and a plan. Its own work items are spike R22 and LLM-14. R22 has one record
of 2026-11-16, with the model server and the load generator on the same GPU machine. Phase 18
(including `R21`, `APP-1`, `R22`, `FEAT-9b` and `LLM-1` to `LLM-15`) entered [BACKLOG.md](BACKLOG.md)
in pull request 368 on 2026-11-24, all `Planned | Out`, and remains gated behind steps 2 and 3 below.

In order:

1. Done on 2026-11-24: the owner decided Q41 (design 0061), Q54
   ([design 0064](design/0064-research-of-2026-11-13-and-route.md)) and Q60 to Q63 (design 0067) at the
   recommended defaults.
2. Spike R21, a reading of what Mesh-LLM already does, is **Partial**: Part 1 reading and comparison table
   landed in pull requests 546 and 550 (`benchmarks/model-bringup/2026-12-03-r21-mesh-llm-part1.md`,
   design 0067 addendum); Part 2 (owner two-machine install and serve) remains. By Q54 no model item is
   built before R21 is recorded.
3. Trial APP-1 (Q40, decided): a coding agent on a Mac with the model on another machine (Q98; LIVA
   follows later). **Partial**: the `2026-12-05` two-machine P2P coding-agent + RTX model server trial landed
   in pull request 590 (`benchmarks/model-bringup/2026-12-05-app1-two-machine-p2p-trial.md`); LIVA follow-up
   remains under Q98.
4. The items that the answers keep enter [BACKLOG.md](BACKLOG.md) as a phase of their own, each
   with files and a check.

Steps 2 and 3 build nothing in the product.

### 0.5.0

Release `0.5.0` serves coding agents and machines that work on one project (Q101, decided by the owner on
2026-11-26; it replaces the order of Q81, which had put language model serving first). It carries bet A of
design 0056 (AX-1, AX-2, AX-3 and CACHE-1) and the coordination layer of
[design 0111](design/0111-team-plan-leases-and-verify-gate.md): a shared plan with a short snapshot, path
leases as git refs, a verify gate, a circuit breaker, a person-merged pull request flow, and a grid mailbox
with wake-ups that replaces the Google Drive hub (TEAM-1 to TEAM-7). Protocol 11 shipped in `0.4.9`, so the
wire changes left for `0.5.0` share protocol 12 (Q117, design 0123). Since Q118 (2026-12-12) `0.5.0` carries
AX-3b (live output) and CACHE-1 on protocol 12; AX-3a (MCP tasks, no wire change) may ship in `0.4.x` first,
and TEAM-6 and TEAM-7 (the mailbox and wake-ups) are parked until a run of several agents shows the Drive hub
is the bottleneck. Until `0.5.0` ships, agents start no new feature and no new design record (Q116). The developer toolset of
[design 0110](design/0110-tools-on-kit-machines.md) (TOOL-1 to TOOL-5) lets machines set up from a USB kit
take every task kind. Items without a wire change (TOOL-1 to TOOL-5, TEAM-1 to TEAM-5, AX-2) may ship in
`0.4.x` after the stability release; a wire change that merges still ships within 48 hours (design 0076,
D1).

## Purpose

### The user story

1. A coding agent works on machine A.
2. Machine B is idle. It has more cores, another operating system, or a GPU.
3. The agent asks the grid, through MCP, to run `cargo test` at its current commit on machine B.
4. Machine B fetches only the files it lacks and reuses its build cache.
5. Machine B runs the tests in isolation and returns the output and the artifacts.
6. The owner installed the binary on both machines and copied the cluster secret. Nothing else was
   set up.

This story generalises the "Done when" of FEAT-4.

### Why this purpose

- It uses what is built: the MCP server, the blob plane, placement by OS and tag, and P2P transport.
- It needs what the backlog already plans: durability (FEAT-1), isolation (FEAT-3), workspaces
  (FEAT-4) and a release (REL-4).
- Its main alternative is SSH to the other machine. OxideSwarm adds placement, deduplicated file
  transfer, deadlines, cancellation, structured results for an agent, and NAT traversal.

### Neighbouring tools

These tools solve nearby problems. The right column says what OxideSwarm does instead, not what the
other tools lack.

| Tool | Built for | OxideSwarm instead |
|---|---|---|
| SSH | Running a command on one known machine | Picks the machine, moves files by content hash, and returns a structured result |
| Bazel remote execution servers, for example Buildbarn or BuildBuddy | Hermetic build actions with a shared action cache | Runs the project's own commands, with no build rewrite |
| sccache-dist, distcc | Distributing compiler invocations | Runs whole commands, test runs included |
| HTCondor | High-throughput batch jobs on pools of machines | Targets a few machines that one person owns, with one binary |
| Ray | Distributed Python applications | Runs any executable, with no API to adopt |
| Nomad, Kubernetes | Services and batch jobs in data centres | Runs from one binary per machine |
| HyperQueue | Task graphs on HPC clusters, from one binary with prebuilt archives for Linux | Also runs workers on macOS, Windows and Android, over authenticated P2P links |
| BOINC | Volunteer computing for research projects | Serves the machines of one owner and the coding agents that owner runs |
| prima.cpp, exo, distributed-llama | Running one language model over several home devices | Runs no model itself. Design 0038 supervises llama.cpp and carries its traffic |

### What the research of 2026-11-08 found

A web research run on 2026-11-08 checked each claim below against its source, with three
independent votes per claim. Each row gives the finding, its source and what this roadmap does
with it.

| Finding | Source | Consequence |
|---|---|---|
| Ray supports multi-node clusters officially on Linux only. macOS and Windows nodes need an opt-in environment variable and run at the user's own risk. Ray on Golem is an MVP tested on Ubuntu and WSL only | [Ray cluster guide](https://github.com/ray-project/ray/blob/ray-2.11.0/doc/source/cluster/getting-started.rst), [Golem limits](https://docs.golem.network/docs/creators/ray/supported-versions-and-other-limitations) | Mixed-OS clusters are a real opening for OxideSwarm |
| Nomad runs clients on Windows, and BOINC has Android clients | [Nomad Windows clients](https://developer.hashicorp.com/validated-designs/nomad/installation-guide/windows-clients) | OxideSwarm is not the only cross-platform grid, and its documents do not claim it |
| HyperQueue ships one statically linked binary. Its README states a per-task overhead below 0.1 ms without a method | [HyperQueue](https://github.com/It4innovations/hyperqueue) | BENCH-1 publishes a method with every number. REL-4 and JOIN-1 match the one-binary install on three systems |
| Joining a Tailscale network takes installing the client and logging in on each device | [What is Tailscale](https://tailscale.com/docs/concepts/what-is-tailscale.md) | JOIN-1 |
| iroh dials by public key, tries a direct path and falls back to a relay. The n0 public relays are rate-limited and meant for development | [iroh hole punching](https://docs.iroh.computer/concepts/holepunching) | LINK-1 shows the path of each link and lets the owner name a relay of their own |
| REAPI v2 names BLAKE3 as a digest function and allows a cache-only server | [remote_execution.proto](https://github.com/bazelbuild/remote-apis/blob/main/build/bazel/remote/execution/v2/remote_execution.proto) | CACHE-1 borrows the ActionCache model. REAPI-1 serves the blob store to REAPI clients without rehashing |
| Over Wi-Fi, splitting a model by layers beats splitting each layer, because a split layer costs a network round trip per layer per token. A published run split a 70B model over a Mac, two PCs with RTX GPUs and a phone. Nobody has reproduced it, and its authors build a competing system | [prima.cpp](https://arxiv.org/abs/2504.08791) | Supports design 0038: a layer split through llama.cpp RPC (D2 to D5). Whether a phone helps as a stage stays open |
| A Hacker News launch adds stars on average, but most of the gain goes to a few repositories. The research could not confirm an effect of the hour of posting | [Study of AI repositories on Hacker News](https://arxiv.org/abs/2511.04453) | Launch only after the release, a demo and the benchmark page (see "Launch") |

Open questions: how often iroh reaches a direct path between the owner's own machines, how often
CACHE-1 hits in the user story, and which features of hosted agent sandboxes coding agents depend
on. The research found no checked measurements of compile farms such as sccache-dist or distcc.

## Principles

1. **One user story first.** Work that does not serve it waits, unless it fixes a security or
   correctness defect.
2. **Honest status.** Use the fixed vocabulary. A claim about hardware needs a dated record of the
   run (BACKLOG rule 9).
3. **Secure off loopback.** Every new path, such as workspaces and tunnels, runs behind the cluster
   handshake.
4. **Small core.** Subsystems outside the user story move behind opt-in Cargo features.
5. **Each phase ends with a check that runs.** A phase is finished when a test passes or a live run is
   recorded.
6. **Core before later work.** Phases A to D are the core. Work in Phase E or in the table of what
   waits starts after the Phase D exit check, unless its row names an earlier gate. Security fixes
   may land at any time. A design record may be written at any time, because it builds nothing.

## Phases

Phases A to D are the core: at their end the user story works and ships as a release. Phase E and
the table of what waits are later work (principle 6).

### Phase A: close the foundations

Goal: finish the short open items, and make CI block on the full suite.

| Item | Work | State on 2026-11-08 (`master` `6723945`) |
|---|---|---|
| SCHED-3 | Give impossible tasks an outcome | Implemented (pull requests 96, 107) |
| MODE-1 | Make `ox-mode` report only what happened | Implemented (pull request 92) |
| TEST-16 | Keep the iroh tests off the network | Implemented (pull requests 95, 109). Neither has a section in BACKLOG |
| TEST-4 | Record a full-suite run with a dummy `cluster.secret` in `HOME` | Implemented (pull requests 29, 112, 115) |
| TEST-6 | Remove `continue-on-error` from `workspace-test` and make every job required on `master` | Implemented (pull requests 67, 124). 21 required checks |
| FEAT-8 | Make the layout tests force a version bump, version the client path, and plan the move off `bincode` 1.x | Implemented (pull requests 40, 110, 120). Dependabot pull request 86 proposes `bincode` 3 |
| MOB-3 | Do not charge evacuation to retry budgets | Implemented (pull request 108) |
| FEAT-11 | Remove dead code and merge the two connection loops in `server.rs` | Implemented (pull requests 125, 126, 127, 131). `compute_intensity` leaves the wire with FEAT-1 |

**Exit check:** no CI job has `continue-on-error`, every job is required on `master`, and the items
above are Implemented.

Passed on 2026-11-08 at `master` `6723945`. The one CI job that is not required is
"p2p wan relay (ignored)", which runs only on a schedule or by hand.

### Phase B: durable and contained

Goal: a master restart loses nothing, and a task cannot reach the worker's secrets.

| Item | Work | State on 2026-11-09 |
|---|---|---|
| FEAT-1 | Journal in `--state-dir`, replay at start, and `ResumeSession` so a master adopts running tasks | Implemented (pull requests 129, 141, 147, 158, 167, design 0046). `tests/master_restart_recovery.rs` is the "Done when" test |
| FEAT-2 | A supervisor per task group that kills the group when the worker dies, on Linux and macOS | Implemented (pull request 123, design 0031) |
| FEAT-3 | An `--isolation` flag with the levels `off`, `fs` and `fs+net`, using Landlock and namespaces on Linux, `sandbox-exec` on macOS, and AppContainer or a restricted token on Windows | Implemented. Design 0033 (Accepted). macOS (`FEAT-3a`, pull request 133), Linux (`FEAT-3b`, pull request 150) and Windows (`FEAT-3c`, pull request 152) are merged. `cargo` inside the Windows AppContainer is `FEAT-3d` (Planned), so a Windows workspace worker runs with `--isolation off` |

This phase comes before workspaces. A workspace keeps the owner's source code on another machine
and runs commands an agent chose. Without FEAT-3 such a command can read `cluster.secret`. Without
FEAT-1 a master restart loses a long build.

**Exit check:** the "Done when" tests of FEAT-1, FEAT-2 and FEAT-3 pass in CI. All three pass
(FEAT-3 on Windows since pull request 152); Phase B is complete.

### Phase C: agent workspaces

Goal: the user story works between two real machines. The design record is
`design/0039-agent-workspaces.md` (Accepted). Its work items W1 to W11 carry out the steps below.

| ID | Work | Removes | State on 2026-11-09 |
|---|---|---|---|
| WS-1 | A named workspace per worker that outlives a task. It holds its own build cache, such as `target/`, under a size bound with least-recently-used eviction | FEAT-4: fresh sandbox per task | Implemented (W2a, pull request 164; W2b, pull request 176; W3, pull request 166) |
| WS-2 | Source by tree sync: the client sends its working directory as a blob tree that follows `.gitignore` and leaves out `.git/`. Only changed files cross the network, files deleted locally are deleted on the worker, and build output stays. Workers need no `git`. Symbolic links and empty directories come later (design 0039, W11) | FEAT-4: whole-project uploads, `.gitignore` | Implemented (W4, pull request 156; W2a and W2b; W5). Symbolic links and empty directories wait for W11 |
| WS-3 | P2P tickets in `connect_master`, with a `STREAM_CLIENT` stream tag, so every client and the MCP server reach a P2P-only master | FEAT-4: TCP-only clients | Implemented (W1, pull request 157; W7, pull requests 170 and 171) |
| WS-4 | `cargo build --offline` when `Cargo.toml` is present, and a `tool:rustc` worker tag | FEAT-10 | Implemented (W8, pull request 165) |
| WS-5 | MCP tools for workspaces, with timeouts suited to builds rather than the 60 s default | FEAT-4: default timeout | Implemented (W5, pull request 168). With a workspace, the task timeout defaults to 1800 s |
| WS-6 | Pipelined and compressed uploads from the client | The input-file limits listed in `docs/reference.md` | Partial. Several blobs in flight from one client (W9, pull request 160) is merged; compression is out of scope (design 0006) |
| WS-7 | A guide in `docs/guides/` for offloading `cargo test` from a coding agent, with a recorded two-machine run | | Implemented. W6 (pull request 174) tests it on Linux, macOS and Windows; W10 (pull request 177) is the [guide](guides/offload-cargo-test.md), with the live run of 2026-11-09 |
| CACHE-1 | Reuse the result of an identical task, keyed by the command, the environment and the input digests (decision Q7) | Exact repeats of a run | Implemented (pull request 412, `v0.5.0`) |

Workspaces work end to end from the CLI and over MCP, between two machines, since 2026-11-09.

CACHE-1 is not part of the exit check. It starts with a design record, and MCP turns it on by
default only after its hit rate on the WS-7 story is recorded.

**Exit check:** the FEAT-4 "Done when" passes between two machines, the second run reuses `target/`,
and the run is recorded with its date. Passed on 2026-11-09: over MCP, a Mac ran `cargo test -p
rusty_grid_core --lib` on a Windows worker at a commit that machine did not have, in 207.4 s cold and
6.6 s warm ([record](guides/offload-cargo-test.md#recorded-two-machine-run)). Phase C is complete
except W11, which is optional.

### Phase D: first release

Goal: someone without Rust installed follows the README and reaches the user story.

| Item | Work | State on 2026-11-09 |
|---|---|---|
| REL-4 | Release workflow on `v*` tags with Linux, macOS and Windows archives, with and without `gpu-wgpu`, and `SHA256SUMS`. An install section in `README.md` | Implemented (pull request 155). The first tag is `v0.1.0` |
| Quick start | From install to the first offloaded `cargo test`, linking [guides/mcp-client-setup.md](guides/mcp-client-setup.md) and the WS-7 guide | Implemented (`README.md`, Quick start) |
| Release notes | A `CHANGELOG.md` entry for the release, with the upgrade order for mixed versions | Implemented: `CHANGELOG.md` `[0.1.0]` with the upgrade order |
| JOIN-1 | One join token that carries the master's address or ticket and the cluster secret, read from standard input (decision Q7) | Partial (pull request 163, design 0048). Checked live on Windows on 2026-11-09. The QR code step waits for AND-1 |
| LINK-1 | `doctor` shows whether each worker is direct or relayed, and the owner can name a relay of their own (decision Q7) | Partial (pull request 159: `LINK` column, checks C7 and C8; pull request 173: `--relay-url` and the [relay guide](guides/self-hosted-relay.md); pull request 548: `oxideswarm mcp --relay-url` and config `relay_url`). A live run through a self-hosted relay is not recorded yet |
| BENCH-1 | A benchmark page for task overhead, repeated uploads and the WS-7 offload, each number with its script and date (decision Q7) | Partial (pull requests 162 and 175). The dated WS-7 offload record (c) exists; the script still has to be run on Linux and Windows |

**Exit check:** a tagged release exists with archives and checksums, and a machine without Rust runs
the WS-7 guide from the README alone, joining with one token (JOIN-1). The benchmark page holds a
dated run of the WS-7 offload (BENCH-1).

Checked on 2026-11-09. [`v0.1.0`](https://github.com/DuongNAD/OxideSwarm/releases/tag/v0.1.0)
has 8 archives and `SHA256SUMS`. The macOS archive (checksum verified) ran the master and the
client, and the Windows archive (checksum verified, no SmartScreen prompt) ran the worker. With
those binaries only, the Quick start command offloaded `cargo test -p rusty_grid_core --lib` from
the Mac to the Windows worker: 249 tests passed, and the repeated run took 7.2 s. The client
machine has Rust installed, but the run did not use it. `oxideswarm join` was checked on the
Windows machine with a build of `5c9e126`, which has the same join code as the release. BENCH-1 (c)
is recorded. Phase D is complete; the Launch section comes next.

### Launch

After the Phase D exit check, and not before it:

1. Record a short demo of the user story: an agent on one operating system runs `cargo test` on a
   machine with another, and the second run is faster.
2. Link the demo, the release and the BENCH-1 page from the top of `README.md`. Every number on the
   page links to its run record (writing standard rule 6).
3. Announce the release, for example on Hacker News.
4. A second demo, one language model larger than any single machine split over several of them,
   waits for LLM-2 and LLM-4 of design 0038 (decision Q4). LLM-1, which routes a prompt to the
   worker that holds a model, can be shown earlier.

These steps are items LAUNCH-2 to LAUNCH-5 of Phase 14 in [BACKLOG.md](BACKLOG.md). The launch waits
for LAUNCH-1: the first `0.4.x` release that passes the exit check of Q80, with dated records of
TEST-24 and TEST-25, one run across two real networks and the first round of ADOPT-1. Until then
a release is for early users who accept the limits under "What is missing".

### Phase E: reach

After the first release, in order of value to the user story:

0. **Machines anywhere (decision Q13, model A):** each person or team runs a cluster, and trusted
   people add their machines to it from any network.
   - **ENROLL-1** ([design 0051](design/0051-machine-identity-and-invites.md)): a key per machine,
     invites that work once, expire and need approval, revocation, and a handshake with forward
     secrecy. Only the master keeps the cluster secret.
   - **JOIN-2** ([design 0052](design/0052-short-code-pairing.md)): join on a LAN with a short code
     such as `7-rocket-violin`.
   - **USB-1** ([design 0053](design/0053-usb-setup-kit.md)): a USB stick that installs, joins and
     starts a worker on macOS, Windows and Linux with one double-click and a passphrase.

   ENROLL-1 comes first. JOIN-2 and USB-1 follow in parallel. The release that ships them is
   `0.2.0`, because ENROLL-1 raises the protocol version to 8.
1. **FEAT-7:** usable rendezvous discovery, so machines on different networks find the master.
2. **FEAT-5:** checkpoints for process tasks, so long jobs resume after a worker loss.
3. **FEAT-6:** real master failover. It starts only after FEAT-1, and needs replicated state,
   renewed leases and a fencing epoch (decision D1).
4. **AND-1 to AND-4:** the Android app. Phones add little to build and test, so the app is built when
   a user needs it.
5. **MESH-2:** deliver relay data to a consumer. It belongs to the mesh's relay role, which
   decision Q3 keeps. **MESH-3** adds grid features to the mesh, which Q3 rules out. Only its
   security part goes ahead, at any time: remove the fallback in which `parse_binary_data` reads a
   hub-local file that a peer names (`crates/agent_mesh/src/bridge.rs`).

### Phase F: scale out

Draft, after the core (principle 6). Goal: the grid runs with hundreds of workers and many
submitters, survives the loss of its master, and grows and shrinks with its queue. The design
record is [design 0050](design/0050-scale-out-architecture.md) (Draft). The target scale is open
(Q8), and SCALE-1 measures where the limits are before any other item is sized.

| ID | Work | Relates to |
|---|---|---|
| SCALE-1 | Load harness: simulated workers at 100, 500 and 1000, with published numbers under the rules of BENCH-1 | Extends BENCH-1 |
| SCALE-2 | Scheduler and queue at scale: indexes, larger batches, cold results out of memory, fair share per submitter | Needs SCALE-1. Fair share needs ECO-3 |
| SCALE-3 | Worker-to-worker blob distribution: workers advertise cached blob ids, the master is tracker and fallback | Needs SCALE-1 |
| SCALE-4 | Master high availability: replicated journal or active-passive with a fencing epoch (Q9) | Supersedes the Design-only part of FEAT-6. Builds on FEAT-1 |
| SCALE-5 | Autoscaling providers driven by queue depth: SSH pool, cloud VMs, Kubernetes (Q12) | Uses JOIN-1 tokens. Needs SCALE-1 |
| SCALE-6 | Multi-site federation. Last, and only if Q8 needs more than one site | Needs SCALE-2 to SCALE-4 |

**Exit check:** the SCALE-1 harness records, with date and hardware, a grid at the worker and
submitter counts of Q8, with scheduling latency inside the bound the owner sets. A run that kills
the master leader loses no accepted task (SCALE-4). A queue backlog starts workers through at least
one provider and idle time drains them (SCALE-5).

### Phase G: product and ecosystem

Draft, after the Phase D exit check; its items run in parallel with Phase F where they do not
depend on it. Goal: other people and tools can install, call and trust OxideSwarm without the
owner's help. Order of priority is open (Q10, Q11).

| ID | Work | Relates to |
|---|---|---|
| ECO-1 | Remote Execution API compatibility: grow the cache facade into remote execution for Bazel, Buck2 and Pants | Grows REAPI-1 (cache only) into the `Execution` service. Needs ECO-2 |
| ECO-2 | Action cache: reuse the result of an identical task | Is CACHE-1. Not duplicated |
| ECO-3 | Multi-tenancy and quotas: tenants, projects, scoped tokens, quotas, audit log | Design 0050 D6 |
| ECO-4 | Observability: Prometheus metrics and OpenTelemetry traces | Design 0050 D7 |
| ECO-5 | Packaging: Homebrew, winget, apt and rpm, a container image, signed and notarized binaries | Extends REL-4 |
| ECO-6 | Client SDKs and a versioned public API | Needs a stable subset of the client protocol |
| ECO-7 | Integrations for coding agents and CI: MCP setups for common agents, a GitHub Actions runner pool on the grid | Extends DOC-7 and `mcp` |
| ECO-8 | Documentation site and community: contributing, governance, security reporting | Extends REL-5 |

**Exit check:** a Bazel project builds twice against the grid and the second build hits the cache
(ECO-1 cache part through ECO-2), a user on each of macOS, Windows and Linux installs from a package
manager and runs the quick start (ECO-5), a Prometheus scrape of a running master returns the
design 0050 series (ECO-4), and a second tenant is refused when over quota (ECO-3). Each result is
recorded with its date.

### Phase H: an open compute network (long term)

Draft, set by the owner on 2026-11-10 as the long-term goal: grow OxideSwarm into an open network
where anyone can offer idle compute and anyone can use it, safely and with checkable results. It is
an operating system for a planet-sized cluster, not a desktop OS. The architecture is
[design 0054](design/0054-open-compute-network.md).

It takes years. Each stage is useful alone:

| Stage | Items | What it adds |
|---|---|---|
| H0 | NET-1 | A WebAssembly task type in today's trusted clusters: one binary for every OS, a first sandbox |
| H1 | NET-2 | Federation between trusted clusters with signed credit accounting (builds on SCALE-6) |
| H2 | NET-3, NET-4 | Public pool alpha: WebAssembly only, redundancy and spot checks, reputation, contributor controls |
| H3 | NET-5 | Native tasks in lightweight VMs; public beta |
| H4 | NET-6, NET-7 | Distributed directory and scheduler; open specification and a neutral steward |
| later | NET-8 | Trusted execution environments for confidential tasks |

The hard problems are not the network. They are:
- trusting strangers' code (sandboxes, design 0054 D2);
- trusting strangers' results (verification, D4);
- fair exchange (credits, D6);
- abuse and governance (D7).

H0 can start after ENROLL-1, because it is useful inside trusted clusters. H1 needs SCALE-6. H2
needs ECO-3 and an independent security review of its threat model.

[Design 0094](design/0094-road-to-a-shared-research-grid.md) (Accepted, 2026-11-19) frames this goal
as a shared research grid: research campaigns that people join, in four stages ordered by who takes
part. Stage 0 is today's personal clusters. Stage 1, trusted circles, adds per-participant quotas
(ECO-9), the first part of NET-4 (NET-9), credits that only display (NET-10) and a pilot campaign
(APP-6), as Phase 19 of [BACKLOG.md](BACKLOG.md). Stage 2, research campaigns, takes H0 and H2
(NET-1, NET-3, NET-4), and the public pool becomes campaigns with one submitter each. Stage 3, an
open research grid, takes H1, H3 and H4 (NET-2, NET-5 to NET-7). Federation (H1) moves after the
campaigns, because volunteers attach their workers to a campaign directly. Money, tokens and
payments stay out (Q96). The owner decided Q94 to Q97 on 2026-11-19.

A project that receives donated compute publishes its outputs and its task code. The draft charter
is [design 0057](design/0057-open-results-charter.md). The owner accepted its principle on
2026-11-10 (Q27 to Q29), and its text still needs a legal review. It is a
condition for using the public pool, not a term of the software licence, and it does not cover a
cluster on its owner's machines.

**Exit check per stage:** the stage table of design 0054, each result recorded with its date. The
stages of design 0094 (D2) have exit checks of their own.

### Frontier program: bets across the phases

Draft, proposed on 2026-11-10; decisions Q19 to Q26 and Q30 are open. The phases above say how the
grid grows. [Design 0056](design/0056-frontier-program.md) says what a person outside the project
would switch to it for, from a research run of 2026-11-10. It moves nothing the owner accepted.

Three properties are the test for its work. A task runs on any machine (portable), outlives the
machine it started on (movable), and leaves evidence of what it did (checkable).

| Bet | What it builds | Items | Lighthouse run |
|---|---|---|---|
| A | Compute shaped for coding agents: several operating systems in one call, sharded test runs, live output, workspace forks, device leases | AX-1 to AX-7, CACHE-1 | One call from an agent tests a change on macOS, Windows, Linux and a real Android phone |
| B | Portable and movable tasks on WebAssembly, with checkpoints a task takes itself | NET-1, WASM-2 to WASM-5 | A job starts on a laptop, the lid closes, and it finishes on another machine with identical output |
| C | Signed receipts, quorum runs, a reproducible release, independent rebuilds | PROOF-1 to PROOF-5 | Two machines with different owners build a release, and the archives match |
| D | Language models served by ordinary machines: one small model per machine behind a gateway | LLM-6 to LLM-8, EDU-1, EDU-2 | A school lab becomes a private assistant for the class from a USB stick, without Internet access |
| E | The commons: Phase H with a first workload (independent rebuilds), rules for a good guest, and a worker image that starts a whole machine from USB or the network | GREEN-1, GREEN-2, EDU-3, IMG-1 to IMG-4, with NET-2 to NET-4 | A school lab works for the grid at night and is back on its own system in the morning. The stage checks of design 0054 |

Order: each bet starts with a short spike that can end it (R1 to R10 and R14). Waves follow the
releases: agents after `0.2.0`, then evidence and portability, then models and classrooms, then
the commons.
Each wave has one protocol version bump at most and ends with a recorded lighthouse run.

The research also questions step 4 of "Launch". In the published run, one model split over home
machines reached about 1.5 tokens per second over Wi-Fi. Design 0056 proposes the classroom run as
the model demo instead (Q25).

**Exit check per bet:** its lighthouse run in design 0056 D7, recorded with script and date.

### Lasting value: trust, a specification, evidence and stewardship

Draft, proposed on 2026-11-10; decisions Q31 and Q33 to Q35 are open.
[Design 0058](design/0058-lasting-value.md) adds no feature. It plans why anyone should trust the
grid, build on it, cite it, and find it alive after its founder has moved on.

| Track | What it builds | Items | Proof run |
|---|---|---|---|
| Assurance | Fuzzing of every parser, deterministic simulation of master and workers with injected faults, a checked model of failover, an inventory of `unsafe`, provenance for releases, an independent review | LV-1 to LV-7 | The nightly simulation ran its seeds and every invariant held |
| Specification | The cluster protocol and the formats written down, with test vectors | LV-8, LV-9 | A decoder written from the specification alone reads every vector |
| Evidence | A citation file and a DOI per release, a measurement study of a school lab, a case study of the development method | LV-10 to LV-13 | The records and the texts are public |
| Stewardship | Governance files, a release runbook, a second person who can release, funding applications | LV-14 to LV-17 | A second person cuts a release from the runbook alone |

Rule: every release ships at least one item of design 0058, and the record takes one lane of work
at most. The first items need nothing else: LV-10, LV-14, LV-5 and the first fuzz targets of LV-1.
They are in [BACKLOG.md](BACKLOG.md) since 2026-11-10, as its Phase 10.

**Exit check per track:** its proof run in design 0058 D6, recorded with its date.

### First users: who gains what, and in which order

Draft, proposed on 2026-11-10. The owner accepted Q37 on 2026-11-11, and Q36 and Q38 on 2026-12-12; Q39 is open.
[Design 0059](design/0059-first-users.md) asks what a person gains from installing the grid, and
orders the work by that. Its statements about users are reasoning until its study or a recorded
run supports them.

| Audience | The job they already have | What is missing | Items |
|---|---|---|---|
| A developer with a coding agent and machines on more than one operating system (first) | Checking a change on Windows, macOS and Linux | One call that fans out and returns one table | AX-1, AX-3 |
| A developer with a slow test suite and a second machine | Waiting for the suite | Shards over several machines, and a number that shows the gain | AX-2, ADOPT-2 |
| The owner of a desktop with a GPU who works on a laptop | Using a local model away from the desk | A routed prompt, and an endpoint that existing clients call | LLM-1, LLM-6 |
| A small team, a lab or a class with idle machines | Batch jobs that run on one machine | A guide per job, batch inference, the classroom profile | ADOPT-4, LLM-8, EDU-1 |
| A maintainer who waits for hosted CI runners or pays for them | CI on three operating systems | Their own machines as runners | AX-7 |

Order: a study of first use with three to five people (ADOPT-1), a run summary (ADOPT-2), AX-1,
AX-2, install scripts with a scripted time to first result (ADOPT-3), guides for common jobs
(ADOPT-4), then LLM-1 and LLM-6. The study may reorder the later steps. ADOPT-1 to ADOPT-4 are in
[BACKLOG.md](BACKLOG.md) since 2026-11-17 (Phase 13).

[Design 0061](design/0061-first-application-model-tunnel.md) (Draft, 2026-11-11) takes the third
row further for one application, LIVA. A trial comes first (APP-1, decided as Q40): an application
on a Mac with the model on another machine, over SSH, with nothing built here. Since 2026-11-24 (Q98)
that application is a coding agent, and LIVA, on hold, follows as the second one. A client tunnel to a model
server (LLM-9), usage records (LLM-10) and a balance per member (LLM-11) are proposals that wait
for the trial records. Q41 (decided on 2026-11-24) and Q43 are decided; Q42 is open.

[Design 0062](design/0062-model-weights-into-remote-memory.md) (Draft, 2026-11-11) plans how a
worker gets a model whose file is on another machine, with no copy on its disk first (Q44,
decided). Spikes R15 to R18 first measure llama.cpp's own push of weights. A model server that
takes its tensors from a stream (LLM-12), a client command that sends them (LLM-13) and the rule
that the head of a split model runs on a worker are proposals. Q45 to Q47 are open.

[Design 0063](design/0063-two-directions-in-parallel.md) (Draft, 2026-11-12) records the owner's
decision to follow two directions in parallel (Q48): compute for coding agents, and a study
kit for a class. It adds one trial to each (APP-2, APP-3) and no feature. It also reads the
owner's simulation project, Anima Engine, as a first workload of the owner's own (APP-4), and
maps what the owner's other projects could give and what the grid does with CPU and GPU. Q49,
Q50, Q52 and Q53 are open.

[Design 0064](design/0064-research-of-2026-11-13-and-route.md) (Draft, 2026-11-13) records what five
research documents found and which statements were checked, and orders the existing items in
seven steps. The first two steps build nothing: the trials of design 0063, then spikes R20 (a
GPU inside the sandbox) and R21 (what Mesh-LLM already does). It adds item SCHED-5. Q54 to Q56
are open.

**Exit check:** the second round of the study is recorded, with measures M15 to M17 of design
0059.

### Proposal of 2026-12-21: an operating-system layer for AI agents

Design only. Not decided. The owner asked on 2026-12-21 to record this proposal, which came from a
conversation outside the project. It adds no item, no decision and no design record: the feature
freeze of Q116 holds until `0.5.0`. After `0.5.0`, a design record may carry it if the owner keeps it.

**The idea.** OxideSwarm grows into a distributed operating-system layer for AI agents and
computing. It runs on top of Windows, macOS and Linux. It manages agents, compute, storage,
identity and permissions across the machines of one person or group, the way an operating system
manages processes and devices on one machine. Phase H already calls the long-term system "an
operating system for a planet-sized cluster, not a desktop OS"; this proposal puts agents at its
centre.

**Not a kernel.** The proposal keeps the host operating systems. This matches Q104 of
[design 0114](design/0114-llm-worker-host.md): no OxideSwarm kernel or unikernel, reopened only if
HOST-1 shows a gap of more than 25 % that a tuned headless Linux does not close. A minimal Linux
image for dedicated nodes already has items: IMG-1 to IMG-4 of bet E.

**Mapping of operating-system concepts.**

| Operating-system concept | Proposed OxideSwarm part | What exists on `master` | Status |
|---|---|---|---|
| Process | An AI agent with a lifecycle | Agents are outside processes that call `oxideswarm mcp` (`crates/cli/src/mcp.rs`) or join the Agent Mesh (`crates/agent_mesh`) | Design only |
| Scheduler | Agent and compute scheduler | `WorkloadScheduler` places tasks, not agents (`crates/master/src/scheduler.rs`) | Partial |
| Memory | Shared agent memory and KV cache | Content-addressed blobs and workspaces (design 0006, design 0039) | Design only |
| File system | Distributed storage | Blob store and persistent workspaces (`blob_store.rs`, `worker/src/workspace.rs`) | Partial |
| User account | Human and agent identity | A key per machine (ENROLL-1, Partial). Agent ids in plan leases are labels, not keys (TEAM-1 to TEAM-5) | Partial |
| Permissions | Per-agent permissions | Dashboard scopes (`crates/master/src/auth.rs`) and placement tags. No per-agent scope | Design only |
| Device driver | Compute backend | Command, GPU (`wgpu`), 3D and model-server tasks | Partial |
| Task manager | Agent and resource monitor | Dashboard, `oxideswarm status`, Prometheus metrics (ECO-4) | Partial |
| App store | Agent and skill registry | None | Design only |

**Agent sharing.** The part the proposal ranks first: a person lends what an agent can do, not
control of the machine. A coding agent may review code; a research agent may summarise papers; a
model server may answer requests. Each owner keeps control of the device, the data and the agent.
Two outside protocols are candidates: [MCP](https://modelcontextprotocol.io/specification/2025-06-18/server/tools)
for tools, which the project already serves, and [A2A](https://a2a-protocol.org/latest/specification/)
for agents that advertise skills and hand work to each other. A2A is not evaluated yet.

**Conditions before agents are shared beyond one owner.** The Agent Mesh today runs `shell_exec` as
the node's OS user, has no OS sandbox on the node, and sends `ws://` traffic in clear text unless a
TLS proxy sits in front ([DEPLOYMENT.md](../DEPLOYMENT.md), [SECURITY.md](SECURITY.md)). The
proposal lists what sharing needs, in line with the
[excessive agency](https://genai.owasp.org/llmrisk/llm062025-excessive-agency/) risk of OWASP:

1. An identity of its own for each agent, a key rather than a label.
2. Least privilege for each task.
3. Isolated execution: FEAT-3 for grid tasks; nothing yet for mesh nodes.
4. Budgets of CPU, GPU, memory and time: per-participant quotas (ECO-9, parked) and contributor
   controls (NET-9).
5. Revocation and an emergency stop: member revocation of ENROLL-1c.
6. A visible activity log: the audit log of ECO-3.
7. Private memory for each user.

**Why a person installs it first.** The proposal names a personal reason before any shared one: use a
light laptop to reach the GPU of a desktop at home, let an assistant hand work to it, lend idle time and
control who may use it. Contributing compute to research campaigns stays voluntary and opt-in.

**Proposed order.** Personal agent management, then controlled agent sharing, then language models
across machines, then links between agent clusters, then the shared research grid of
[design 0094](design/0094-road-to-a-shared-research-grid.md).

**Conflicts with accepted decisions.** These must be settled before a design record:

- Q3 keeps agent work on MCP, not on new grid features for the Agent Mesh (MESH-3 is not built).
  An agent manager on the mesh reopens Q3.
- "Distributed LLM" must say what it promises. Design 0038 splits one model over machines for
  capacity only (G2): one request is not faster than on one machine, and expert parallelism across
  machines is a non-goal. Bet D serves one small model per machine behind a gateway. A KV cache shared
  across machines has no design. A first measurement agrees with design 0038: one 139,031-parameter
  decoder split over two local processes on one Mac needed ten exchanges per ten-token answer, so with
  a requested 10 ms wait per exchange the median answer took 134 ms, against 15 ms when the whole model
  ran on the second process
  ([record of 2026-12-21](../benchmarks/model-bringup/split-local/2026-12-21-decoder.md); a toy model,
  CPU only, simulated waits, no LAN). The proposal therefore prefers the whole model on one machine that
  has room, and a split only when no machine can hold it.
- Agent sharing between strangers is Stage 2 or later of design 0094, after verification (NET-3)
  and sandboxes for strangers' code (NET-1, NET-5).

**Proposed names.** "OxideSwarm OS" as a long-term label: OxideSwarm Desktop (Windows, macOS,
Linux), OxideSwarm Node OS (a minimal Linux for dedicated machines, IMG-1 to IMG-4) and OxideSwarm
Cluster (labs, universities, companies). The proposal keeps the name OxideSwarm. The owner has not
decided on a label.

**Neighbouring projects of the owner.** Lyra, the owner's assistant (a separate repository), as the
interface people talk to; Anima Engine as the simulation workload of research campaigns (APP-6).

**Exit check:** none. The owner either drops the proposal or asks for a design record after `0.5.0`.

## What waits, and why

| Area | Items | Why it waits | Plan |
|---|---|---|---|
| 3D generation and rigging | 3D-2, 3D-3 | It does not serve the user story | Frozen. Since FEAT-11 (pull request 127), `gen3d` and `autorig` build only with the opt-in Cargo feature `3d` |
| Language model inference | LLM-1 to LLM-5 ([design 0038](design/0038-large-language-model-inference.md)) | LLM-2 needs FEAT-1 and FEAT-8. LLM-4 is a new transport | LLM-1 (a guide and a script, size S) can start at any time. LLM-2 to LLM-5 start after Phase C. The research of 2026-11-08 supports the layer split of D2 to D5 for home networks. Release `0.5.0` is named for serving across machines (design 0067); [Releases](#releases) lists what comes before it has items |
| Remote Execution API cache | REAPI-1 | It serves Bazel and Buck2 users rather than the user story, and adds a gRPC listener | After CACHE-1, cache-only. The `Execution` service is not planned |
| GPU kernels | FEAT-9 | Decision D6 keeps the built-in `GpuCompute` task a benchmark. GPU programs run as command tasks instead (FEAT-9a, FEAT-3e, [guides/gpu-workloads.md](guides/gpu-workloads.md)) | A task type with a user kernel is not planned. State "benchmark only" in `README.md` and `PROJECT.md`, as FEAT-9 asks |
| Agent Mesh grid features | MESH-3 | MCP already lets agents submit work. Two agent interfaces split the effort | Not built (decision Q3). The removal of the hub-local file fallback, a security fix, landed in pull requests 114 and 132 |
| Agent Mesh relay data | MESH-2 | It does not serve the user story | Phase E |
| Distributed training | TRAIN-1 to TRAIN-5 ([design 0045](design/0045-distributed-training.md)) | It does not serve the user story. Until FEAT-3 a training task can read the worker's `cluster.secret`, and long rounds need FEAT-1 and FEAT-5 | After the Phase D exit check (decision Q6). TRAIN-1, independent runs, comes first |

LLM inference, training, Android and 3D become candidates for a later phase once Phase F lands.
This makes no commitment: each still needs its own owner decision. Workloads that split well, such
as TRAIN-1's independent runs, may also run in the open network of Phase H.

## Decisions for the owner

The owner accepted Q1 to Q5 on 2026-11-07, and Q6 and Q7 on 2026-11-08. Q8 to Q12 were open until the owner accepted their recommended defaults on 2026-11-09: the
right column is a recommended default, not a decision, and no work depends on it until the owner
answers.

Q60 to Q63 were asked in [design 0067](design/0067-multi-node-llm-serving-and-admission.md) and
decided on 2026-11-24; they are in this table. Q64 to Q79 are decided and recorded where they were asked:
Q64 to Q67 in [design 0076](design/0076-protocol-compatibility-and-release-train.md), Q68 to Q72 in
[design 0082](design/0082-task-extension-slot.md) and Q73 to Q79 in
[design 0083](design/0083-one-version-window.md).

| ID | Question | Decision |
|---|---|---|
| Q1 | Is "a coding agent runs builds and tests on the machines its owner has" the purpose? | Yes |
| Q2 | Freeze 3D and move it behind an opt-in Cargo feature? | Yes, together with FEAT-11 |
| Q3 | Keep the Agent Mesh as a second way for agents to submit grid work? | No. MCP is the agent interface. The mesh keeps its relay role and gets no new grid features |
| Q4 | When does language model work start? | LLM-1 at any time. LLM-2 to LLM-5 after Phase C |
| Q5 | Make every CI job a required check on `master` (TEST-6)? | Yes |
| Q6 | When does distributed training start? | After the Phase D exit check. Design 0045 records the direction, and nothing is built before then |
| Q7 | Add the items from the research of 2026-11-08? | Yes. JOIN-1, LINK-1 and BENCH-1 join Phase D. CACHE-1 joins Phase C outside its exit check. REAPI-1 waits |
| Q8 | What scale does the Phase F exit check target: how many workers and how many submitters? | 500 workers and 20 submitters on one site, with 1000 workers as a stretch run of SCALE-1 |
| Q9 | Which HA approach does SCALE-4 build: active-passive with a fencing epoch, or a Raft-replicated journal? | Active-passive first, with the journal format and the epoch fixed so Raft can replace the replication layer later |
| Q10 | Which comes first for builds: compatibility with the Remote Execution API (ECO-1) or the grid's own API and MCP (ECO-6, ECO-7)? | The own API and MCP first, REAPI cache-only next, remote execution last |
| Q11 | Which licence and is there a commercial or hosted offering? | Keep `MIT OR Apache-2.0`. No hosted offering decided; revisit after the first release |
| Q12 | Which autoscaling providers does SCALE-5 build first? | SSH pool, then Kubernetes, then one cloud |
| Q14 | How does the open network (Phase H) count contribution: credits, money or tokens, or nothing? | Credits that only display: never spent, sold or transferred, with no cash value; no money, tokens or payments. Decided by the owner on 2026-11-19 through Q96 ([design 0094](design/0094-road-to-a-shared-research-grid.md)). The earlier recommendation, credits spent on running work, is not adopted |
| Q15 | Which sandbox for strangers' code comes first: WebAssembly or lightweight VMs? | Open. Recommended: WebAssembly first (one binary for every OS, deterministic, cheap to verify), VMs in H3 |
| Q16 | Which workloads does the public pool take first? | Open. Recommended: open-source CI builds and tests, Monte Carlo and parameter sweeps, rendering; all split well and can be checked |
| Q17 | Who governs the network once it has outside users? | Open. Recommended: the owner until then, then a neutral steward with an open specification |
| Q18 | When does Phase H start? | Open. Recommended: H0 after ENROLL-1; H1 after SCALE-6; H2 after ECO-3 and an external security review |
| Q19 | Accept the direction of design 0056: tasks that are portable, movable and checkable, and the dogfood rule? | Yes, decided by the owner on 2026-12-12 ("Duyệt hết", approving the decision list of the review of 2026-12-12) |
| Q20 | May the spikes R1 to R4 of design 0056 run now, beside Phase E? | Open. Recommended: yes. A spike builds nothing in the product |
| Q21 | Move NET-1, the WebAssembly task type, from stage H0 into the second wave of design 0056? | Open. Recommended: yes, after spike R1, behind a Cargo feature |
| Q22 | Which bet follows the `0.2.0` release? | Bet A. Superseded by Q81 and Q101, which placed bet A in `0.5.0`; closed on 2026-12-12 |
| Q23 | Which format do execution receipts use, and where is the log? | Open. Recommended: an in-toto statement with a SLSA provenance predicate, and a log of our own first |
| Q24 | Does spike R6, GPU for WebAssembly tasks, reopen decision D6? | Open. Recommended: no. D6 stands until R6 has a record |
| Q25 | Is there a lab for the classroom run (EDU-1), and in which term? Accepting it adds a second user story | Open. Owner |
| Q26 | How does the agents' time split between design 0056 and Phases F and G? | Open. Recommended: one lane on Phases F and G, two on the current wave |
| Q27 | Accept the principle of the charter in design 0057: outputs and task code of donated compute are open, later products are free, private clusters are not covered, and the charter binds the owner? | Yes, decided by the owner on 2026-11-10. The charter's text still needs a legal review (CHARTER-1) |
| Q28 | How long may a project keep outputs of donated compute before it publishes them? | At most six months after a batch ends, and no delay for outputs that are checks. Decided by the owner on 2026-11-10 |
| Q29 | Which licences do the outputs and the task code of donated compute use? | CC BY 4.0 for outputs, CC0 allowed; any licence the Open Source Initiative approves for code. Decided by the owner on 2026-11-10 |
| Q30 | Does OxideSwarm aim to replace the operating systems installed on machines? The owner raised it on 2026-11-10 | Open. Recommended: no. It stays a program on every system. The worker image of design 0056 (IMG-1 to IMG-4), which the owner added to the plan the same day, is the part that is built |
| Q31 | Accept design 0058 and its rule: every release ships at least one of its items, and it takes one lane at most? | Open. Recommended: yes |
| Q32 | Which items of design 0058 come first? | Decided by the owner on 2026-11-10 for the first items: LV-10, LV-14, LV-5 and the first targets of LV-1 are in the backlog. The order of the rest is open. Recommended: LV-2 and LV-8 next |
| Q33 | May the repository's history and review records be the data of a published case study (LV-12)? | Open. Owner. Recommended: yes for what is already public in the repository |
| Q34 | Will the owner apply for an independent security review and for funding (LV-6, LV-16)? | Open. Owner |
| Q35 | May user guides be translated into Vietnamese, with English as the source? | Open. Recommended: yes. Writing standard rule 1 then says so |
| Q36 | Accept the first audience of design 0059 (a developer with a coding agent and machines on more than one operating system, then one with a slow test suite) and its order of work? | Yes, decided by the owner on 2026-12-12 ("Duyệt hết", approving the decision list of the review of 2026-12-12) |
| Q37 | Will the owner run the first round of the study of first use (ADOPT-1), and with how many people? | Yes, decided by the owner on 2026-11-11: the owner runs it with three to five people, before AX-1 starts. No session has run yet |
| Q38 | Which items of design 0059 enter the backlog first? | ADOPT-2 for one task now; ADOPT-3 and ADOPT-4 after the first round of ADOPT-1. Decided by the owner on 2026-12-12 ("Duyệt hết", approving the decision list of the review of 2026-12-12) |
| Q39 | Keep the rule that the binaries send no usage data, so that numbers about users come only from the study and from public counts? | Open. Recommended: yes |
| Q40 | Does a trial of LIVA on the owner's Mac, with the language model on another machine, come before any build item of design 0061? | Yes, decided by the owner on 2026-11-11. No trial has run yet |
| Q41 | After that trial: build the client tunnel (LLM-9 of design 0061) before the gateway (LLM-6), and let LLM-4 reuse it? | Yes, decided by the owner on 2026-11-24, if the trial records show that the remote model is worth using |
| Q42 | Is encryption per hop enough for the tunnel of design 0061, so that the master can read the model traffic it relays? | Open. Recommended: yes while every machine has one owner; end to end, with ENROLL-1, before a cluster of several owners uses it |
| Q43 | Does the balance of design 0061 (LLM-11) only display, or does it refuse a member whose balance is below zero? | Display only; it refuses nobody. Decided by the owner on 2026-11-19 through Q96 (design 0094) |
| Q44 | Is the path to develop the one where model weights go from the file on one machine into the memory of another, with no file written there first (design 0062)? | Yes, decided by the owner on 2026-11-11. Nothing is measured or built yet |
| Q45 | For design 0062, in which order: the spikes R15 to R18, then one worker that runs the whole model (LLM-12, LLM-13), then the head rule for a split model? | Open. Recommended: that order. The split keeps its place in design 0038 |
| Q46 | How does the model server of design 0062 that loads from a stream exist: a patch to `llama-server`, offered upstream and built from source by the worker's owner, with no binary in a release? | Open. Recommended: yes, after spike R17; no server of our own |
| Q47 | For a split model: the rule that the master runs on the head's machine, or a direct data channel between two nodes? | Open. Recommended: the rule; a channel gets a design record of its own if spike R18 shows that the extra hop matters |
| Q48 | Are two directions followed in parallel: compute for coding agents (bet A of design 0056) and a study kit for a class (design 0063)? | Yes, decided by the owner on 2026-11-12. No trial has run yet |
| Q49 | Does `README.md` get a sentence that puts compute for coding agents first (design 0063)? | Open. Recommended: not yet; after trial APP-2 and after the neighbours are read |
| Q50 | After trial APP-3 of design 0063, how do the owner's study tools reach a fellow student: through the student's own agent, or through a model served from one strong machine of the class? | Open. Recommended: wait for the notes of APP-3 |
| Q51 | For the workload of design 0045 D6, which grades edits to the weights of a small model: does the first step use only edits that others have published, with no paid model that writes them? | Open. Recommended: yes; spike R19 needs no paid model |
| Q52 | Does Anima Engine, the owner's simulation project, become the public showcase of the grid: a world that the machines of several people evolve together (design 0063, D5)? | Open. Recommended: not yet; after trial APP-4 and after Anima Engine has a release of its own |
| Q53 | Which of the owner's workloads is FEAT-9 (GPU workloads beyond the benchmark) designed for first: 3D assets through Blender, or the grading and training of models (design 0063, D6)? | Open. Recommended: 3D assets through Blender, after trial APP-4; workers already report Blender |
| Q54 | Do the model items (LLM-1, LLM-6, LLM-12, LLM-13) wait for spike R21 of design 0064, and close where Mesh-LLM already does the work? | Yes, decided by the owner on 2026-11-24: no model item is built before R21 has a record |
| Q55 | Does AX-3 get a long-running MCP call that works without the tasks extension (design 0064, D2), with the extension used when a client has it? | Yes, decided by the owner on 2026-12-12 ("Duyệt hết", approving the decision list of the review of 2026-12-12): the synchronous call with progress stays for clients without the tasks extension (Codex and Cursor on 2026-12-09); Claude Code gets the extension. See Q118 for the split of AX-3 |
| Q56 | Does a task get a field for the video memory it needs, as part of FEAT-9 (design 0064)? | Yes, approved by the owner and implemented in `FEAT-9a` ([design 0068](design/0068-task-vram-accounting.md)) |
| Q57 | Does the 24-hour run of TEST-25 use the owner's three machines (a Mac and two Windows machines, awake on mains power), apart from the trial cluster (design 0065)? | Yes, decided by the owner on 2026-11-19: the 24-hour soak runs on the owner's three machines, now (apart from the trial cluster) |
| Q58 | If TEST-24 shows that a dropped transfer sends the whole blob again, do uploads resume from the last chunk (design 0065)? | Decided by the owner on 2026-11-19: decide from the T5 and T9 records over a relay; nothing changes before them |
| Q59 | Is 8 GiB the largest file of TEST-24, or the size of a model the owner plans to run (design 0065)? | Decided by the owner on 2026-11-19: 8 GiB first; add a model's size when design 0062 names one |
| Q60 | Does trial APP-1 grow with spike R22, which measures throughput against the number of concurrent requests (1 to 32), before the concurrency limits of LLM-9 or EDU-1 are fixed (design 0067)? | Yes, decided by the owner on 2026-11-24. The R22 record of 2026-11-16 is the first; each GPU machine that serves a model gets one |
| Q61 | Do LLM-6 and LLM-9 place requests by the requests in flight and the measured knee point instead of the fewest open tunnels, with an `interactive` band (LIVA) ahead of a `batch` band (agents, a class) (LLM-14, design 0067)? | Yes, decided by the owner on 2026-11-24. The cap also counts prompt plus answer tokens against the server's pool, because the R22 record shows answers cut short with no deferred request |
| Q62 | When FEAT-9b reports live GPU memory, does a worker report the memory the OS lets it use (DXGI budget minus usage on Windows, `recommendedMaxWorkingSetSize` on Metal, NVML free with a safety margin on Linux) rather than the physical VRAM (design 0067)? | Yes, decided by the owner on 2026-11-24 |
| Q63 | Do direct fast links between machines (Thunderbolt bridge, direct 2.5G/10G Ethernet) carry worker-to-worker and client-to-worker data with session tickets minted by the master and a fallback to LAN, QUIC or the master (Q47, SCALE-3, design 0067)? | Yes, decided by the owner on 2026-11-24, after single-hop LLM-9 works; not part of the first 0.5.0 |
| Q80 | Is stability a release of its own after `0.4.0`, with no wire change, that ends with the exit check of "Stability" in [Releases](#releases), before any item of `0.5.0` is built? | Yes, at the recommended default, on the owner's go-ahead in chat on 2026-11-17. Ten of the 28 runs for pushes that finished on `master` on 2026-11-16 failed, and two failing tests have no item |
| Q81 | What does `0.6.0` carry? | Superseded by Q101 on 2026-11-26. Before that: bet A of design 0056 (AX-1, AX-2, AX-3 and CACHE-1), after the first round of ADOPT-1 (Q37). The recommended default, on the owner's go-ahead in chat on 2026-11-17. It serves the purpose of Q1, and no release has shipped it |
| Q82 | Are the ten exit checks of [design 0088](design/0088-evaluation-of-2026-11-17-and-what-finished-means.md) the meaning of "finished", so that the items it names enter the backlog and the work outside its stop line is not counted as open work for completion? | Yes, decided by the owner on 2026-11-17. The items are Phase 13 of [BACKLOG.md](BACKLOG.md) |
| Q83 | May AX-1 to AX-3 and CACHE-1 start as soon as the first round of ADOPT-1 is recorded, whether or not release `0.5.0` has shipped? | Yes, decided by the owner on 2026-11-17. The release numbers follow what merges (design 0076, D1) |
| Q84 | Do agent id claims (design numbers, Q ids, phases, item ids) live on the hub rather than in a file in the repository ([design 0087](design/0087-shared-coordination-state.md))? | Decided by the owner on 2026-11-17: the hub |
| Q85 | Is claiming an id and reporting changed files with `activity` a rule for every agent, including the Claude Code sessions (design 0087)? | Decided by the owner on 2026-11-17: yes, from when COORD-1 and COORD-2 land |
| Q86 | May the coordinator copy its process lessons from its private Claude memory into `AGENT_RULES.md` and `CLAUDE.md` (design 0087, COORD-3)? | Decided by the owner on 2026-11-17: yes; done (COORD-3) |
| Q88 | Do AX-1 and AX-2 start with Anima Engine as their first user once APP-4 has a record, instead of waiting for the first round of ADOPT-1 (Q83, [design 0089](design/0089-anima-engine-first-workload.md))? | Yes. Decided on 2026-11-17 by the owner's delegation ("bạn cứ làm những thứ tốt nhất theo ý bạn") at the recommended default |
| Q89 | Does VERIFY-1 (`submit --verify`, client side) ship in a `0.4.x` release (design 0089)? | Yes. Decided on 2026-11-17 by the owner's delegation |
| Q90 | May the README headline of BENCH-3 name Anima Engine and show its numbers, or does it use the synthetic workload only ([design 0093](design/0093-benchmarks-worth-showing.md))? | Open. Recommended: measure both; name Anima Engine only if the owner agrees and its repository is public, otherwise say "a deterministic agent-based simulation" |
| Q91 | What happens to the hand-typed interconnect report in `benchmarks/interconnect/` (design 0093)? | Open. Recommended: unlink it from the README and stop calling it a benchmark there; keep the file with its header as a record of one run |
| Q92 | Is "copy and run over ssh" a baseline in BENCH-4 (design 0093)? | Open. Recommended: no, local baselines only, because it needs an SSH server on the Windows machine; yes if the owner turns one on |
| Q94 | What is the first research problem: the workload of the Stage 1 pilot (APP-6), and the rule for choosing the first Stage 2 campaign ([design 0094](design/0094-road-to-a-shared-research-grid.md))? | Decided by the owner on 2026-11-19 at the recommended answer: an Anima Engine parameter sweep in deterministic CPU mode for the pilot; the first Stage 2 campaign chosen after the pilot's record, among workloads that split into independent tasks, verify by a checksum or a cheap check, can publish code and outputs under design 0057 and hold no personal data |
| Q95 | Who takes part in the Stage 1 pilot (design 0094)? | Decided by the owner on 2026-11-19 at the recommended answer: the owner and three to five people the owner already knows, with about ten machines on at least two home networks and at least two machines of each system in use, each agreeing to the campaign sheet before joining |
| Q96 | Are credits display only: not transferable, never spent or sold, with no cash value, in every stage of design 0094? | Yes, decided by the owner on 2026-11-19 at the recommended answer. It closes Q14 for the research grid and Q43 |
| Q97 | Does Stage 1 of design 0094 run in parallel with release `0.5.0`? | Yes, decided by the owner on 2026-11-19 at the recommended answer: one lane at most beside `0.5.0` and bet A, with implementation merged after the stability release (Q80) and docs-only or test-only work before it |
| Q98 | Does trial APP-1 run with another application while LIVA is on hold (design 0061)? | Yes, decided by the owner on 2026-11-24: a coding agent that uses an OpenAI-compatible endpoint (for example aider or opencode); LIVA follows as the second application once it starts on macOS and has its Cloud provider |
| Q101 | What does `0.5.0` carry: language model serving (design 0067), or coding agents and machines on one project (bet A and design 0111)? | Coding agents and machines on one project, with protocol 11; language model serving moves to `0.6.0`. Decided by the owner on 2026-11-26 ("Là 0.5.0"). It replaces the release order of Q81 |
| Q103 | Can the wait for `0.4.6` and the releases after it be shorter? | Yes, decided by the owner on 2026-11-27 ("làm cả ba"): (1) the exit check counts runs (three days, 30 green runs for pushes in a row) instead of seven days; (2) the TEST-24 and TEST-25 records move to `0.4.7`; (3) `0.4.7`, `0.4.8` and `0.4.9` follow two to four days apart, since their code waits as reviewed drafts. On 2026-11-27 `master` had 60 green runs for pushes in a row since the last failure (2026-11-24 18:43 UTC) |
| Q108 | Can the wait between `0.4.x` releases after `0.4.6` be shorter than one to two days? | Yes, decided by the owner on 2026-12-01: tag a `0.4.x` release as soon as the `master` head after its last merge has three runs in a row (push or `workflow_dispatch`) with every job green on Linux, macOS and Windows, with no day count. A failing run resets the count unless the failure already has an item and is recorded as a known flake on that item. Targets: `0.4.7` ~2026-12-02, `0.4.8` ~2026-12-04, `0.4.9` ~2026-12-06 |
| Q109 | Should the `UPD-1` ed25519 release signing key live strictly offline with a two-key rotation overlap window compiled into `oxideswarm` ([design 0118](design/0118-remote-update.md))? | Yes, decided by the owner on 2026-12-12 ("Duyệt hết", approving the decision list of the review of 2026-12-12): offline root signing key plus a two-key overlap window during rotation; until the owner makes the key, production builds fail closed with exit `21` |
| Q110 | Should Step 2 master-driven rolling worker updates require explicit per-worker `--allow-remote-update` (default off) on Protocol 11, with workers still verifying the compiled-in project ed25519 key locally ([design 0118](design/0118-remote-update.md))? | Yes, decided by the owner on 2026-12-12 ("Duyệt hết", approving the decision list of the review of 2026-12-12): explicit opt-in per worker (default off), one worker at a time (drain, verify locally, swap, rejoin), optional master blob-store mirror. Step 2 is outside the finish line of design 0088 (Q116) |
| Q111 | Should `release.yml` sign `SHA256SUMS.sig` in GitHub Actions via an owner-approved protected environment secret, or should the owner sign and upload `SHA256SUMS.sig` offline at tag time ([design 0118](design/0118-remote-update.md))? | Offline, decided by the owner on 2026-12-12 ("Duyệt hết", approving the decision list of the review of 2026-12-12): the owner signs `SHA256SUMS` on an offline machine at tag time and uploads `SHA256SUMS.sig`; no signing secret lives in GitHub Actions, so a taken-over GitHub account holds neither the key nor a signature. This replaces the recommended Actions secret |
| Q115 | Should `PWR-4` ("keep awake while working") default to on while on mains power, off on battery, with a tray toggle `"Keep awake while working"` ([design 0121](design/0121-worker-sleep-resilience.md) D5, decided alongside the tray's contributor controls)? | Decided by the owner on 2026-12-07: keep awake only while a task runs and only on mains power; never on battery; never blocks lid-close or a user's own sleep; tray toggle `"Keep awake while working"`, default **on** |
| Q116 | Which items added after the finish line of design 0088 (2026-11-17) count as inside it, and what may agents start before `0.5.0`? | Decided by the owner on 2026-12-12 ("Duyệt hết", approving the decision list of the review of 2026-12-12): TRAY-1..4, UPD-1, PWR-3, PWR-4, BUG-22, BUG-49 and CI-3 are outside the line (no condition E1–E10 names them; the release signing key is still made, for TRIAL-1, Q109). Feature freeze until `0.5.0`: no new feature and no new design record; bulk mutant-killing pull requests no longer merge straight into `master`. The repository housekeeping of the same list is deferred to [guides/repo-housekeeping.md](guides/repo-housekeeping.md) |
| Q117 | How does the protocol 12 train run (design 0123)? | Option A, decided by the owner on 2026-12-08 and recorded on `master` on 2026-12-12: one shared protocol 12 (`CURRENT = 12`, `MIN = 11`), refusing peers `v0.4.0`..`v0.4.8`. Pull request 668 merges only inside the 48-hour window of `0.5.0` together with AX-3b and CACHE-1 (design 0076 D1), not before |
| Q118 | What does `0.5.0` carry after AX-1, AX-2 and TEAM-1..5? | Decided by the owner on 2026-12-12 ("Duyệt hết", approving the decision list of the review of 2026-12-12): AX-3 splits into AX-3a (MCP tasks and the 2026-07-28 negotiation, keeping the synchronous call of Q55; no wire change, may ship in `0.4.x`) and AX-3b (live output, on protocol 12). CACHE-1 stays in `0.5.0` because condition E8 names it. TEAM-6, TEAM-7, NET-10, ECO-9 and the other open feature pull requests outside the line are parked, not closed |
| Q119 | Which minimum Rust version does the workspace declare? | 1.96, decided by the owner on 2026-12-12 ("Duyệt hết", approving the decision list of the review of 2026-12-12). Every CI job already builds with 1.96.0 and none built with 1.91 |
| Q120 | Does the evidence of condition E7 of design 0088 suffice? | Yes, decided by the owner on 2026-12-12 ("Duyệt hết", approving the decision list of the review of 2026-12-12): TEST-24 (8 GiB between two machines on 2026-11-24) and the 24-hour loopback soak of TEST-25 on Windows on 2026-12-05 (`all_passed: true`) meet E7; the three-machine soak is not rerun |
| Q13 | Which ecosystem comes first: (A) each person or team runs a cluster that trusted people add machines to from any network, or (B) a public grid where strangers run each other's code? | A, decided by the owner on 2026-11-09: ENROLL-1, JOIN-2 and USB-1 at the top of Phase E. B needs VM-level isolation per task, abuse handling and its own design, and waits for real users |

## Risks

| Risk | Mitigation |
|---|---|
| Effort spreads over many partial subsystems | Principle 1, and the table of what waits |
| Agents run arbitrary commands on the owner's machines | Phase B before Phase C. MCP already refuses a remote master without a secret (SEC-2) |
| A wire layout change breaks mixed versions | FEAT-8 in Phase A |
| `bincode` 1.x is unmaintained (RUSTSEC-2025-0141) | The FEAT-8 plan. Review pull request 86 against the layout tests in `crates/core/src/wire_layout_tests.rs` |
| Documents drift from the code | The writing standard in [README.md](README.md), and a BACKLOG Index kept current |
| A launch claims more than the evidence shows | BENCH-1, writing standard rule 6, and the order in "Launch" |
| Links that fall back to the n0 public relays are rate-limited | LINK-1 |
| Phases F and G pull effort from the user story before the release | Principle 6: they start after the Phase D exit check. SCALE-1 first, to size the rest from numbers |
| A scale claim without a measurement | SCALE-1 and writing standard rule 6 |

## Status log

- 2026-11-07: Draft written from the completion backlog at `master` `5c518b5` and from design 0038.
- 2026-11-07: The owner accepted Q1 to Q5. Status set to Accepted.
- 2026-11-08: Phase A states updated at `master` `5df82df`. WS-2 follows design 0039, a tree
  sync instead of a commit checkout. Decision Q3 applied to MESH-2 and MESH-3. The protocol version
  row corrected: the master does check a worker's version.
- 2026-11-08: Phases A to D named the core, and principle 6 added: later work starts after the
  Phase D exit check. The owner accepted Q6. Distributed training (design 0045) added to the table
  of what waits.
- 2026-11-08: Phase A passed its exit check at `master` `6723945`. Phase B states added: FEAT-2 is
  Implemented, FEAT-1 is Partial (its wire layer and store, pull requests 141 and 129, are merged),
  and FEAT-3 has an open pull request. "Where the project stands" moved to the
  same commit: containment and the wire layout check now work, and their rows left "What is
  missing". The 3D and Agent Mesh rows of "What waits" record what FEAT-11 and MESH-3 landed.
- 2026-11-08: FEAT-3 is Partial at `master` `4e1aeb3`: the core and macOS (`FEAT-3a`, pull request
  133) are merged. The "What is missing" row now names Linux and Windows only.
- 2026-11-08: A web research run added "What the research of 2026-11-08 found", three rows of
  neighbouring tools and the Launch section. The owner accepted Q7: JOIN-1, LINK-1 and BENCH-1 in
  Phase D, CACHE-1 in Phase C outside its exit check, and REAPI-1 in the table of what waits.
- 2026-11-09: States updated at `master` `b7f112f`. FEAT-1 is Implemented (pull requests 147, 158,
  167 on top of 129 and 141) and leaves "What is missing", with "Durability" and "Isolation" rows
  added to "What works". FEAT-3 has Linux (pull request 150); Windows is open as pull request 152.
  FEAT-10 and WS-4 are Implemented (pull request 165). Phase C and Phase D tables gained a state
  column: workspaces are Partial (W1, W2a, W3, W4, W8, W9 merged; W5 open as pull request 168; W2b,
  W6, W7, W10 not started), and REL-4 is Implemented with no tag cut. JOIN-1, LINK-1 and BENCH-1
  are Partial.
- 2026-11-09: Draft added at the owner's request to grow OxideSwarm into a large project: Phase F
  (scale out, SCALE-1 to SCALE-6), Phase G (product and ecosystem, ECO-1 to ECO-8), the ambition in
  the Summary, a note in "What waits", and open decisions Q8 to Q12. The architecture is
  [design 0050](design/0050-scale-out-architecture.md) (Draft). Nothing the owner decided moved.
- 2026-11-09: The owner accepted Q8 to Q12 with their recommended defaults. Phases F and G are
  Accepted; design 0050 stays a Draft until SCALE-1 has numbers.
- 2026-11-09: Phases B and C are complete. FEAT-3 is Implemented with Windows (pull request 152),
  and the live two-machine run of the user story passed (Mac client and master, Windows worker),
  recorded in [guides/offload-cargo-test.md](guides/offload-cargo-test.md#recorded-two-machine-run)
  and as BENCH-1 (c) in `benchmarks/grid/`. Phase D: the Quick start and the `0.1.0` release notes
  are written, and the first tag is `v0.1.0`.
- 2026-11-09: Phase D exit check passed with the released `v0.1.0` binaries on a Mac and a Windows
  laptop (details under Phase D). Phases A to D, the core, are complete.
- 2026-11-09: The owner chose ecosystem model A (Q13) and asked for machines on any network and a
  USB setup kit. ENROLL-1, JOIN-2 and USB-1 (designs 0051 to 0053) head Phase E.
- 2026-11-10: The owner set a long-term goal: an open, worldwide compute network on top of
  OxideSwarm. Phase H (NET-1 to NET-8) is added from [design 0054](design/0054-open-compute-network.md)
  (Draft), with open decisions Q14 to Q18. Nothing in Phases E to G moved.
- 2026-11-10: Draft added at the owner's request for a research and development plan: the frontier
  program of [design 0056](design/0056-frontier-program.md), with bets A to E, spikes R1 to R9,
  lighthouse runs and open decisions Q19 to Q26. A web research run of 2026-11-10 supplied its
  findings. Nothing in Phases E to H moved.
- 2026-11-10: The owner proposed that research done with compute the project mobilises is free and
  public. [Design 0057](design/0057-open-results-charter.md) (Draft) turns this into a charter for
  the public pool of Phase H, with open decisions Q27 to Q29. It builds nothing.
- 2026-11-10: The owner accepted Q27 to Q29 with their recommended defaults: the charter's
  principle, an embargo of at most six months, and CC BY 4.0 for outputs. The charter's text still
  needs a legal review (CHARTER-1), and nothing is built.
- 2026-11-10: The owner asked whether OxideSwarm should become an operating system that replaces
  the installed ones, and then added a bootable worker image to the plan. Design 0056 gained IMG-1
  to IMG-4, spike R10 and lighthouse L6. Q30 is open, and the first non-goal of design 0054
  stands until it is decided.
- 2026-11-10: Draft added at the owner's request for further directions that make the project
  worth remembering: [design 0058](design/0058-lasting-value.md), with items LV-1 to LV-17, spikes
  R11 to R13, proof runs V1 to V4 and open decisions Q31 to Q35. It adds no feature, and nothing
  moved.
- 2026-11-10: The owner put the first items of design 0058 into the backlog (LV-1, LV-5, LV-10 and
  LV-14, Phase 10 of [BACKLOG.md](BACKLOG.md)). Q32 is decided for these.
- 2026-11-10: Draft added at the owner's request on what a user gains and which upgrades make
  people use the project: [design 0059](design/0059-first-users.md), with items ADOPT-1 to
  ADOPT-4, measures M15 to M17 and open decisions Q36 to Q39. Nothing moved, and no item entered
  the backlog.
- 2026-11-11: The owner accepted Q37 with the recommended default: the owner runs the first round
  of the study of first use (ADOPT-1 of [design 0059](design/0059-first-users.md)) with three to
  five people, before AX-1 starts. No session has run yet. Q36, Q38 and Q39 stay open, and no
  item entered the backlog.
- 2026-11-11: [Design 0059](design/0059-first-users.md) gained a screening question before the
  first round of ADOPT-1, from the owner's observation that fellow students have no job that
  waits for a machine. The order of work stays as it is until the answers are in.
- 2026-11-11: [Design 0059](design/0059-first-users.md) names LIVA, the owner's desktop assistant,
  as a first application for the audience with a GPU desktop and a laptop. It needs LLM-1 and
  LLM-6 here and an endpoint setting in LIVA; neither is built, and no order changed.
- 2026-11-11: The table of what exists now lists the MCP tool `workspaces`, which
  `crates/cli/src/mcp.rs` has had since FEAT-4. Designs 0033, 0038, 0054 and 0056 gained notes
  from an outside reading of the plans on the same day; no item, order or decision changed.
- 2026-11-11: The owner described the roles of the owner's two projects: OxideSwarm carries
  model traffic, secures it and keeps the account, and LIVA gives people a reason to use it.
  [Design 0061](design/0061-first-application-model-tunnel.md) records that and sets a trial
  first (Q40, decided): LIVA on a Mac with the model on another machine. LLM-9 to LLM-11 are
  proposals, Q41 to Q43 are open, Q14 stays open, and no item entered the backlog.
- 2026-11-11: Spike R14 joined [design 0056](design/0056-frontier-program.md) at the owner's
  word: time the fetch of a model file, its load and the first token on two machines, to find
  the slowest segment before anything is built for it. It can run with the trial of
  [design 0061](design/0061-first-application-model-tunnel.md). No record exists yet.
- 2026-11-12: Draft added at the owner's request of 2026-11-11:
  [design 0062](design/0062-model-weights-into-remote-memory.md), on a worker that runs a model
  whose file is on another machine, with no copy written to its disk first (Q44, decided), and
  on the head of a split model. It has spikes R15 to R18, items LLM-12 and LLM-13 and open
  decisions Q45 to Q47. Nothing is measured or built, and no item entered the backlog. The
  spike of design 0056 that was numbered R11 on 2026-11-11 is R14, because R11 to R13 are the
  spikes of design 0058.
- 2026-11-12: Draft added at the owner's word:
  [design 0063](design/0063-two-directions-in-parallel.md). The owner agreed to follow two
  directions in parallel (Q48, decided): compute for coding agents, and a study kit for a
  class. It has trials APP-2 and APP-3 and open decisions Q49 and Q50. On the same day design
  0062 gained rows 16 to 34 of what llama.cpp does today, from nine research documents that
  the owner supplied and that were checked against their sources. Nothing is measured or
  built.
- 2026-11-12: [Design 0045](design/0045-distributed-training.md) gained D6 at the owner's
  word: a workload for independent runs that grades, on several workers, edits which another
  model wrote into the weights of a small model. It has spike R19 and decision Q51. Nothing is
  built or measured.
- 2026-11-13: [Design 0063](design/0063-two-directions-in-parallel.md) gained D5 at the
  owner's word: Anima Engine, the owner's simulation project, read as a first workload of the
  owner's own and not yet as a reason for other people to install a worker. It has trial APP-4
  and decision Q52. No code of it was run.
- 2026-11-13: Design 0063 gained D6 at the owner's word: a map of what the owner's other
  projects could give, and a statement from the code of what the grid does with CPU and GPU
  today and what is missing (FEAT-9, video memory for a task, SCHED-4). It has decision Q53.
- 2026-11-13: Draft added at the owner's request:
  [design 0064](design/0064-research-of-2026-11-13-and-route.md), from five research documents
  that the owner supplied. It names the basis of each finding, orders the existing items in
  seven steps, and adds spikes R20 and R21, item SCHED-5 and open decisions Q54 to Q56.
  Nothing is built or measured, and no item entered the backlog.
- 2026-11-14: Draft added at the owner's request:
  [design 0065](design/0065-large-transfer-and-long-run-tests.md), tests for large transfers and
  long runs. The end-to-end blob tests move at most about 5 MiB per file, and no record measures a
  cluster over hours. It adds TEST-24 to TEST-26 (Planned) and open decisions Q57 to Q59. Nothing
  is built.
- 2026-11-15: Owner approved `Q56`, implemented as `FEAT-9a` ([design 0068](design/0068-task-vram-accounting.md), pull request 232): `TaskRequirements::vram_mb` (protocol v9, store v3), CLI `--vram-mb`, MCP `vram_mb`, Web UI `vram_mb`, and master scheduler VRAM budget tracking with anti-starvation hold-back.
- 2026-11-15: DOC-10. "Where the project stands" now describes `f4a4a74` (release 0.2.0 plus SCALE-2 and FEAT-9a): new rows for per-machine keys, adding a machine, discovery, scale work and observability, and the open limits found by the audit of 2026-11-15 (BUG-19, BUG-20, SEC-10 to SEC-15). This file is the only roadmap: section 5 of `PROJECT.md` links here, and the untracked `docs/ROADMAP_AND_VISION.md` draft of 2026-11-11 was moved out of the repository (its six sound points had already landed through pull request 206). No item, order or decision changed.
- 2026-11-16: "Where the project stands" describes `96ce571`. BUG-19, BUG-20 and SEC-14 left the row of open audit findings (pull requests 236, 241, 237); SEC-10 to SEC-13 and SEC-15 stay.
- 2026-11-17: "Where the project stands" describes `e25d0ce` (release 0.3.0 plus protocol 10). New row
  "Upgrades" in "What works". The row of open audit findings left "What is missing": SEC-10 to SEC-13
  and SEC-15 are Implemented (pull requests 238, 256, 257, 239 and 258), and AND-5 is too (pull request
  240). New rows there for the one-version limit and for language model serving, and the GPU row says
  what runs today. "Next: 0.4.0" became "Releases": a table from `0.3.0` to `0.6.0`, the CI record of
  2026-11-16 under "Stability", and the steps before `0.5.0` has items. Q80 and Q81 are new and open.
  No item, order or accepted decision changed.
- 2026-11-17: Q80 and Q81 take their recommended defaults on the owner's go-ahead in chat ("do it
  your way", after both were put to the owner the same day). A stability release with no wire change
  comes after `0.4.0` and before any item of `0.5.0` is built, and it ends with the exit check under
  "Stability". `0.6.0` carries bet A of design 0056, after the first round of ADOPT-1. The row of
  `0.4.0` now says that the owner agreed to its tag once pull request 280 is merged. Nothing entered
  the backlog.
- 2026-11-17: [Design 0088](design/0088-evaluation-of-2026-11-17-and-what-finished-means.md) added
  (Draft): an evaluation of `master` `16b2a38` on ten criteria, a stop line and ten exit checks as a
  proposal for what "finished" means. It proposes CI-1, MAINT-2 and DOC-11 and names nine items of
  designs 0056, 0058 and 0059 for the backlog. Q82 and Q83 are open. Nothing entered the backlog.
- 2026-11-17: The owner decided Q82 and Q83 of design 0088 at the recommended default, and the
  record is Accepted. The ten exit checks are what "finished" means, and the items of bet A may
  start before release `0.5.0` ships. The items that design 0088 names are not in the backlog yet.
- 2026-11-17: The twelve items that design 0088 names entered [BACKLOG.md](BACKLOG.md) as Phase 13:
  CI-1, MAINT-2, DOC-11, ADOPT-1 to ADOPT-4, AX-1 to AX-3, LV-4 and LV-15, all Planned. CI-1 records
  the cause of the cancelled runs and jobs of 2026-11-16 that "Stability" lists.
- 2026-11-19: The owner stated the ultimate goal: the people who use OxideSwarm pool their machines to
  research one problem together. Section "Ultimate goal: a shared research grid" added, and Phase H
  points to [design 0094](design/0094-road-to-a-shared-research-grid.md) (Draft), which orders the
  road as research campaigns in four stages. Its Stage 1 is Phase 19 of [BACKLOG.md](BACKLOG.md)
  (ECO-9, NET-9, NET-10, APP-6). Q94 to Q97 are open.
- 2026-11-19: The owner decided Q94 to Q97 at the recommended answers ("Approve as recommended").
  Design 0094 is Accepted. Q96 closes Q14 and Q43: credits only display, and no money, tokens or
  payments.
- 2026-11-26: The owner decided Q101: release `0.5.0` carries bet A of design 0056 and the coordination layer
  of design 0111 (shared plan, path leases, verify gate, circuit breaker, merge flow, grid mailbox with
  wake-ups), with protocol 11; language model serving (design 0067) moves to `0.6.0`. Q101 replaces the order
  of Q81. Design 0110 (a developer toolset on USB kit machines, Q99 decided the same day) feeds it. The
  Releases table, "Before 0.6.0 has items" and the section `0.5.0` changed.
- 2026-11-26: The owner kept the seven days of clean `master` runs of Q80 (so `0.4.6` comes around
  2026-12-01) and approved a plan for the `0.4.x` releases that follow, all without a wire change: `0.4.7`
  the developer toolset on USB kit machines (design 0110) and contributor controls (NET-9, design 0113),
  `0.4.8` the coordination layer for coding agents without the mailbox (TEAM-1 to TEAM-5, design 0111),
  `0.4.9` the tray app (design 0112). Their work is prepared as draft pull requests while `0.4.6` waits.
  The dates are estimates; a release still takes what is merged (design 0076, D1), and every tag needs
  the owner.
- 2026-11-27: Q103 decided by the owner: a shorter exit check for `0.4.6` (three days and 30 green runs for pushes), the TEST-24 and TEST-25 records move to `0.4.7`, and `0.4.7` to `0.4.9` follow a few days apart. New estimates: `0.4.6` about 2026-11-28, `0.4.7` about 2026-11-30, `0.4.8` about 2026-12-03, `0.4.9` about 2026-12-10.
- 2026-11-28: Updated stale post-`0.4.6` sentences in "Where the project stands", "Releases", "Stability" (noting `v0.4.6` satisfied Q103 with `TEST-103` and `TEST-104` open), and "Before 0.6.0 has items" (noting Phase 18 entered [BACKLOG.md](BACKLOG.md) in PR 368, all `Planned | Out`).
- 2026-12-01: Q108 decided by the owner: shortened the wait between `0.4.x` releases from one to two days to three runs in a row (push or `workflow_dispatch`) green on Linux, macOS and Windows on the `master` head after the last merge (no day count; failures reset unless already tracked as a known flake on an item). Updated target dates: `0.4.7` ~2026-12-02, `0.4.8` ~2026-12-04, `0.4.9` ~2026-12-06.
- 2026-12-06: Updated "Releases" (`0.4.8` and `0.4.9`) and "Before 0.6.0 has items" (`APP-1` Partial) for `origin/master` `dfaf88de`: recorded merged `AX-2` (`#584`, guide `#590`), `BUG-48` (`#585`), `BUG-51` (`#587`), `APP-1` two-machine P2P trial (`#590`), `TEST-25` 24 h Windows 11 loopback soak (`#611`), and E5 hardening (`#589`, `#593`, `#595`, `#597`–`#610`).
- 2026-12-08: Refreshed `0.4.9` release preparation against `origin/master` `08b948ea` (`#648` R2): recorded `ENROLL-1c` step 2 (`#596`, `STORE_FORMAT_VERSION = 5` with backward-compatible read of `1..=4` and rollback backup note), `BUG-54` (`#663`), `TEST-111` (`#655`), `TEST-112` (`#659`), and security/coverage/guide PRs `#652`–`#665`.
- 2026-12-12: The owner approved the decision list of the review of 2026-12-12 ("Duyệt hết"). Decided Q19, Q36, Q38, Q55, Q109, Q110 (yes), Q111 (the owner signs `SHA256SUMS.sig` offline, not in GitHub Actions) and closed Q22 and Q81 as superseded. New: Q116 (TRAY-1..4, UPD-1, PWR-3, PWR-4, BUG-22, BUG-49 and CI-3 are outside the finish line of design 0088; feature freeze until `0.5.0`), Q117 (Option A of 2026-12-08 for protocol 12 recorded; pull request 668 merges only inside the `0.5.0` window), Q118 (AX-3 splits into AX-3a and AX-3b, CACHE-1 stays, TEAM-6, TEAM-7, NET-10 and ECO-9 are parked), Q119 (MSRV 1.96) and Q120 (E7 met). `0.4.9` is recorded as released on 2026-12-08. The repository housekeeping (merged branches, branch protection, Dependabot, parked pull requests) is deferred by the owner and written down in [guides/repo-housekeeping.md](guides/repo-housekeeping.md).
- 2026-12-13: Recorded the Q103 `master` push CI window count (4 consecutive all-green push runs `48108028988`, `48214957430`, `48215002800`, `48215032596`, and 11 runs with zero failing tests since `48093692064` on 2026-12-08 15:27Z after claiming `TEST-118` and `TEST-119`) and aligned "Where the project stands" with the shipped `0.4.9` release.
- 2026-12-13 (WB18/WB24): Synced day-progress rows in `BACKLOG.md` and `ROADMAP.md`: `AX-3a` (`#691`, MCP `2026-07-28` tasks + `Q55` bounded `wait_ms`, no wire change), `P1.4` (`#687` shared `fs_safety::is_link_or_reparse`; `#692` MCP open), `BUG-57` (`#686`), `BUG-58` (`#689`), `TEST-104` (`#513`, 20/20 Windows loop), and `TEST-119` (`#695`) Implemented; linked `CACHE-1` (`#412` Draft), `BUG-55` (`#694`), `BUG-56` (`#685`), `BUG-60` (`#696`), `BUG-61` (`#697`), `TEST-118` (`#690`), `MA4` 6-target fuzz PR (`#693`), and `Q111` offline signing rework (`#651` Draft); added `TEST-120`–`TEST-125` and `BUG-59`–`BUG-72`.
- 2026-12-21: Recorded the proposal of an operating-system layer for AI agents in the Phases section ("Proposal of 2026-12-21"), as the owner asked, with the local split-decoder measurement of the same day (`benchmarks/model-bringup/split-local/`). Design only; no item, decision or design record is added while Q116 holds.
- 2026-12-22: Added the draft plan after `0.5.0` ([design 0125](design/0125-plan-after-0-5-0.md)) to the Summary. It proposes four items and asks Q121 to Q124; nothing enters the backlog before the owner answers.
