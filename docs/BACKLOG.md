# Completion backlog

Open work on OxideSwarm, in execution order. Each work item stands alone, so it can be handed to a
coding agent without other context.
The text of each Implemented item is in [BACKLOG-ARCHIVE.md](BACKLOG-ARCHIVE.md), under the same phase heading.

Snapshot: 2026-11-01, commit `3a1c120` (`master` at `c427f8b` plus pull request 3).
Line numbers refer to that commit. If a line has moved, search for the named symbol.
The Index and the status log are kept current. The rest of the file describes the snapshot.

## Is the project finished?

This section is the snapshot of 2026-11-01 and is not updated. The current state is the Index
below and the status log at the end.

No. One master on a trusted LAN running command tasks works and is well tested. Most features
beyond that path are partial, and several documents mark them as finished.

| Area | Status | State at the snapshot |
|---|---|---|
| Task queue, scheduler, placement, worker failover | Implemented | Integration and chaos scripts pass |
| Secret handshake and AEAD on TCP | Implemented | Hardening waits on a branch (INT-3) |
| Inline file staging | Partial | A task can corrupt the cache (BUG-1). Declared outputs can vanish silently (BUG-2) |
| Content-addressed file transfer | Partial | On a branch, not merged. Review fixes are open (INT-4, INT-5) |
| MCP server | Partial | Runs short commands. Security gaps (SEC-1, SEC-2). Cannot offload a build (MCP-1, FEAT-4) |
| Master restart and master failover | Design only | Nothing survives a restart (FEAT-1). Nothing sends the claim message (FEAT-6) |
| Mobile coordination | Partial | Battery tiers work. Thermal tiers and keepalive are wrong (MOB-1, MOB-2) |
| Android app | Partial | Does not compile (AND-1). The in-app master is a stub (SEC-3) |
| 3D pipeline | Partial | SDF tier and built-in rigger work. The AI tier is a stub (3D-1). Default submit fails (BUG-3) |
| GPU compute | Partial | Seeded matrix benchmark only (FEAT-9) |
| Mid-task checkpoints | Partial | `BuiltinTest` only (FEAT-5) |
| Agent Mesh | Partial | Hub access control works. Data ends in memory (MESH-2). No attach to a running master (MESH-3) |
| Release and packaging | Planned | No tags, no binaries, truncated Apache licence (REL-1, REL-4) |

These parts were checked and need no rework:

- Framing and format dispatch, and the secret handshake on TCP and QUIC.
- Session-bound task ownership, worker failover and failover sweeps.
- Placement, `Engine::hold_back`, strict GPU gating and host CPU backpressure.
- The GEMM product check before `Status: VERIFIED_OK`.
- Process tree kill on cancel and timeout for `Command`, `ShellScript` and `RustCompilation`.
- Path validation and symlink-safe artifact collection.
- `oxideswarm doctor` checks C1 to C6.
- Agent Mesh hub token, `from` enforcement and `Origin` / `Host` guards.
- All 106 relative Markdown links. All 65 `[[test]]` paths.

## Rules for the executing agent

1. Read `CLAUDE.md` and `docs/README.md` before the first change.
2. Work in the order of the index below. An item starts after the items in its "Needs" column.
3. Use one branch and one pull request per item. Never push to `master`. Merge only when the checks
   are green and the owner has approved the merge.
4. For a bug, write the failing test first, then the fix.
5. Evidence "Reproduced" means the behaviour was observed on 2026-11-01. Evidence "Read" means it
   comes from reading the code. Confirm a "Read" item before you fix it. If the code disagrees,
   write that in the status log and skip the item.
6. Follow the wire rule in `CLAUDE.md`: a new variant or field goes into the public enum, both
   mirror enums and all four `From` impls.
7. A change to behaviour, a CLI flag, a port, an environment variable or a default updates
   `docs/reference.md` and gets a design record, in the same pull request.
8. Never read or write the real `~/.oxideswarm`. Give child processes a temporary `HOME` and
   `USERPROFILE` with `Command::env`.
9. Do not write "verified on hardware" without a dated record of the run.
10. Stop and ask the owner when an item is marked "Owner" in the index.
11. Set an item to Implemented only after its "Done when" checks pass. Add a status log line.

Run these gates before every pull request. All of them must pass.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo check -p rusty_grid_master --no-default-features --locked
cargo test --workspace --lib --locked
cargo audit
```

## Test baseline

Results on an Apple Silicon Mac with Rust 1.96.0, at `3a1c120`, with a temporary `HOME`:

| Check | Result |
|---|---|
| CI on Linux, macOS and Windows (fmt, clippy, unit tests, audit) | Pass, run 40269419930 |
| `./test_integration.sh` | Pass |
| `./run_chaos_test.sh` | Pass |
| `python3 tests/test_launcher_scripts.py` | Pass |
| `python3 tests/run_mesh_simulation_tests.py` | Pass, but it tests a Python reference hub only |
| `cargo test --workspace --no-fail-fast` | 1392 passed, 19 failed in 9 test targets |
| The same, with a dummy `cluster.secret` in `HOME` | Six more tests fail (TEST-4) |

Use this baseline to tell an old failure from a new one.

| Group | Tests | Cause | Item |
|---|---|---|---|
| Needs Blender on a Windows path | Seven tests in `crates/worker/tests/test_challenger_m3_blender_job_object.rs` | Not gated | TEST-1 |
| Unix process tree | Three tests in `test_challenger_m2_job_object.rs`, `test_job_object_tree_kill_resilience`, `test_job_object_creation_and_lifecycle` | `JobObject` is a no-op on Unix, and two tests spawn without their own process group | TEST-1, SEC-5 |
| Timing budget | `test_marching_cubes_watertightness_and_speed` | 50 ms budget in a debug build | TEST-1 |
| Host battery | `test_a_healthy_master_that_acks_heartbeats_is_never_dropped`, `test_aborting_the_worker_task_closes_its_connection_to_the_master`, `test_adversarial_cancel_worker_queued_concurrency_throttle` | Pass when `pmset` reports no battery | TEST-2 |
| Stale or starved | `test_challenger_cascading_worker_crashes_exhaust_retries`, `test_capability_queries_under_connect_disconnect_stress` | See TEST-3 | TEST-3 |
| Flaky | `test_adversarial_worker_connect_via_master_p2p_ticket` | 5 s budget for a P2P connection | TEST-3 |

Run the suite without host noise as follows, on a macOS development machine. The fake `pmset`
reports no battery. Replace `<SCRATCH>` with an empty temporary directory.

```bash
mkdir -p <SCRATCH>/bin <SCRATCH>/home
printf '#!/bin/sh\nexit 0\n' > <SCRATCH>/bin/pmset
chmod +x <SCRATCH>/bin/pmset
env PATH=<SCRATCH>/bin:$PATH HOME=<SCRATCH>/home USERPROFILE=<SCRATCH>/home \
  CARGO_HOME=$HOME/.cargo RUSTUP_HOME=$HOME/.rustup \
  cargo test --workspace --locked --no-fail-fast
```

## Decisions for the owner

The defaults let work continue. The owner can overrule any of them before the item starts.

| ID | Question | Default | Items |
|---|---|---|---|
| D1 | Build master failover now, or record it as design only? | Design only until FEAT-1 is done | FEAT-6 |
| D2 | Keep the in-app Android master? | Delete it, the app is a worker only | SEC-3 |
| D3 | Integrate a real 3D model, or stay with the SDF tier? | Stay with the SDF tier and fail honestly | 3D-1 |
| D4 | Publish crates to crates.io? | No, set `publish = false` | REL-4 |
| D5 | Rewrite git history to remove owner data? | No, scrub the current tree only | REL-2 |
| D6 | Is a user GPU kernel in scope? | No, label GPU compute as a benchmark | FEAT-9 |
| D7 | Keep `scripts/agent_bridge.py serve-secret`? | Delete it | SEC-4 |
| D8 | May a `rusty-grid.toml` in the working directory still configure `worker` and `submit`? | No. Skip it with a notice on stderr, as `mcp` already does. `--config ./rusty-grid.toml` still loads it | SEC-10 |
| D9 | Keep the `/api/chat` route, which runs `agy` on the master host, in the master dashboard? | Remove it from the master. If it stays, it needs Admin scope and an opt-in flag | SEC-14 |
| D10 | Should the quick start lead with `oxideswarm invite` (a revocable key per machine) instead of the join token (the raw cluster secret, with no expiry)? | Yes, once ENROLL-1c cuts every lane of a revoked member | ENROLL-1, DOC-9 |
| Q13 | Which ecosystem comes first: (A) each person or team runs a cluster that trusted people add machines to, or (B) a public grid where strangers run each other's code? | A, decided by the owner on 2026-11-09. B waits for real users and its own design | ENROLL-1, JOIN-2, USB-1 |
| Q99 | How does Rust reach machines set up from the USB kit? | Decided by the owner on 2026-11-26: the full toolset, Python, Rust (GNU) and Git in the Windows kit plus tool packs ([design 0110](design/0110-tools-on-kit-machines.md)) | TOOL-1 to TOOL-5 |
| Q100 | Where do task path leases live first: git refs on the project's remote, or the master? | Git refs: no wire change, visible to people, survive a master restart ([design 0111](design/0111-team-plan-leases-and-verify-gate.md) D3) | TEAM-2 |
| Q102 | Tray app toolkit: a native tray menu with the dashboard in the browser, or a Tauri window? | Decided by the owner on 2026-11-27: the native tray menu (`tray-icon`, `muda`), with the dashboard in the browser ([design 0112](design/0112-tray-app-for-contributors.md) D5; Tauri was measured at 18 times the binary size and 10 times the crates) | TRAY-1 |
| Q104 | Build an OxideSwarm operating system or bare-metal kernel to run local models faster? | Decided by the owner on 2026-11-27: no; reopen only if HOST-1 shows a gap above 25 % that a tuned headless Linux does not close ([design 0114](design/0114-llm-worker-host.md)) | HOST-1 |
| Q105 | Write an inference engine of our own? | Decided by the owner on 2026-11-27: no; run upstream engines through `LLM-12`, custom kernels only as ordinary tasks ([design 0114](design/0114-llm-worker-host.md)) | LLM-12, HOST-3 |
| Q115 | Should `PWR-4` ("keep awake while working") default to on while on mains power, off on battery, with a tray toggle `"Keep awake while working"` (decided alongside the tray's contributor controls: pause, limits)? | Decided by the owner on 2026-12-07: keep awake only while a task runs and only on mains power; never on battery; never blocks lid-close or a user's own sleep; tray toggle `"Keep awake while working"`, default **on** ([design 0121](design/0121-worker-sleep-resilience.md) D5) | PWR-4 |

## Index

Size is S, M or L. "Owner" means the item needs a person, a device, a decision or an approval to
merge.

On 2026-11-15, at `master` `cd0f2c19` plus SCALE-2 (PR 227) and FEAT-9a (PR 232): 77 items Implemented, 8 Partial and 37 Planned. Five items
were added on 2026-11-08 from the research recorded in [ROADMAP.md](ROADMAP.md): CACHE-1, REAPI-1,
JOIN-1, LINK-1 and BENCH-1. Fourteen items (SCALE-1 to SCALE-6 and ECO-1 to ECO-8) were added on
2026-11-09 from Phases F and G of the roadmap and [design 0050](design/0050-scale-out-architecture.md). Four items (LV-1, LV-5, LV-10 and LV-14) were added on 2026-11-10 from [design 0058](design/0058-lasting-value.md).
One item (TEST-23) was added on 2026-11-11 from a CI failure on Windows.
Three items (TEST-24 to TEST-26) were added on 2026-11-14 from
[design 0065](design/0065-large-transfer-and-long-run-tests.md).
Eleven items (BUG-19, BUG-20, SEC-10 to SEC-15, AND-5, DOC-9 and DOC-10) were added on 2026-11-15
from the audit of `c2462e3` (Phase 11). With FEAT-9a (pull request 232) the Index then held 77
items Implemented, 8 Partial and 48 Planned. On 2026-11-16, after BUG-19, BUG-20, SEC-14, DOC-9
and DOC-10, with SEC-10, SEC-13 and AND-5, and with TEST-27 added, it holds 85 Implemented, 8 Partial
and 41 Planned. After BUG-21 ([design 0077](design/0077-windows-relative-task-executables.md)), it holds
86 Implemented, 8 Partial and 41 Planned. After SEC-11, SEC-12, SEC-15 and MAINT-1 (pull requests 256 to 259), it holds
90 Implemented, 7 Partial and 38 Planned (135 items).
Phase 12 adds twelve items (PROTO-1 to PROTO-4, TEST-28 to TEST-32, SEC-16, BUG-22 and CLI-2), so
the table holds 147 items: 91 Implemented (PROTO-1 counts as Implemented with its pull request),
7 Partial and 49 Planned.
After TEST-28 and TEST-30 (Implemented), TEST-27 and TEST-31 (Partial) and three new flaky tests
(TEST-33 to TEST-35), it held 150 items: 93 Implemented, 9 Partial and 48 Planned.
Recounted on 2026-11-17 after pull requests 267 to 286 and PROTO-3 and PROTO-4 (pull request 274; PROTO-5, TEST-39 to
TEST-47, BUG-23 and BUG-24 added): 165 items, 105 Implemented, 13 Partial and 47 Planned.
On 2026-11-17 the twelve items of Phase 13 were added from
[design 0088](design/0088-evaluation-of-2026-11-17-and-what-finished-means.md) (Q82). Counted from the rows, the table
then holds 178 items: 106 Implemented, 13 Partial and 59 Planned.
Then Phase 14 (LAUNCH-1 to LAUNCH-5) and TEST-48 were added: the table holds 184 items, 106 Implemented, 13 Partial and 65 Planned.
Then Phase 15 (COORD-1 to COORD-3, design 0087) was added and implemented: 187 items, 109 Implemented, 13 Partial and 65 Planned.
Then TEST-49 and Phase 16 (APP-4, VERIFY-1, APP-5, design 0089) were added: 191 items, 109 Implemented, 13 Partial and 69 Planned.
After VERIFY-1 (pull request 296): 191 items, 110 Implemented, 13 Partial and 68 Planned.
Recounted on 2026-11-18 after pull requests 299 to 318 (BUG-25, BUG-26, TEST-23 Partial, TEST-27, TEST-42 to
TEST-51, CI-1 Partial, VERIFY-2, BENCH-2; Phase 17 from design 0093 added; TEST-32 corrected to Implemented by
pull request 267; APP-4 Partial): 201 items, 126 Implemented, 15 Partial and 60 Planned.
Recounted on 2026-11-19 from the rows, after pull requests 340 to 359 (354 still open): LV-4, LV-5, LV-15,
BENCH-3, TEST-23 and TEST-41 Partial; BUG-29 to BUG-32, BENCH-8, ADOPT-2 and TEST-55 Implemented; BENCH-8, BENCH-9,
BUG-32 and TEST-55 added. With MAINT-2 (pull requests 323, 325 and 331) and TEST-29 Implemented, SEC-16 Partial
and SEC-17 added, the table holds 215 items: 143 Implemented, 18 Partial and 54 Planned; 26 open items are In and
46 are Out.
Then TEST-56 (pull request 361, open; its `Line` value `In` stays until merged): 216 distinct items, 144 Implemented, 18 Partial and 54 Planned; 26 remaining open items are In and 46 are Out.
Then BENCH-9 Partial (pull request 354) and SEC-18 added: 216 items, 143 Implemented, 19 Partial and 54 Planned;
27 open items are In and 46 are Out.
Recounted from the rows on 2026-11-22 after `LV-14` Partial: 247 items, 171 Implemented, 23 Partial and 53 Planned; 25 open items are In and 51 are Out.
Recounted on 2026-11-21 from the rows after items through TEST-84, APP-6, and FEAT-9 Implemented: 247 items, 172 Implemented, 21 Partial and 54 Planned; 25 open items are In and 50 are Out (TEST-56 keeps `Line` `In` while pull request 361 is marked open).
Recounted on 2026-11-21 after LV-10 (steps 1–3) and PROTO-5 Partial: 247 items, 172 Implemented, 23 Partial and 52 Planned; 25 open items are In and 50 are Out.
Recounted on 2026-11-21 after SCHED-5 Implemented (plus SCHED-4c and SCHED-4d implemented while SCHED-4 stays Partial pending live 2-machine hardware batch): 247 items, 173 Implemented, 23 Partial and 51 Planned; 25 open items are In and 49 are Out.
Recounted on 2026-11-22 after Wave 2 (`FEAT-5` and `MESH-2` Implemented and archived, `AX-1` Partial, `TEST-41` and `TEST-61` updated): 247 items, 175 Implemented, 24 Partial and 48 Planned; 25 open items are In and 47 are Out.
Recounted on 2026-11-22 after Wave 3 (`3D-2`, `3D-3`, and `MESH-3` Implemented and archived; `AX-2` Partial): 247 items, 178 Implemented, 24 Partial and 45 Planned; 25 open items are In and 44 are Out.
Recounted on 2026-11-23 after TEST-85 was added (TEST-56 loses its `Line` value now that pull request 361 is merged): 248 items, 178 Implemented, 24 Partial and 46 Planned; 26 open items are In and 44 are Out.
Recounted on 2026-11-23 after TEST-23, TEST-61, SEC-16 and CI-1 were closed on the owner's delegation: 248 items, 182 Implemented, 20 Partial and 46 Planned; 22 open items are In and 44 are Out.
Recounted on 2026-11-23 after TEST-85 Partial (pull request 417): 248 items, 182 Implemented, 21 Partial and 45 Planned; 22 open items are In and 44 are Out.
Recounted on 2026-11-23 after TEST-86 (In) and BUG-36 (Out) were added: 250 items, 182 Implemented, 21 Partial and 47 Planned; 23 open items are In and 45 are Out.
Recounted on 2026-11-23 after TEST-41 Partial (pull request 419): 250 items, 182 Implemented, 21 Partial and 47 Planned; 23 open items are In and 45 are Out.
Recounted on 2026-11-23 after TEST-41 Partial (pull request 420): 250 items, 182 Implemented, 21 Partial and 47 Planned; 23 open items are In and 45 are Out.
Recounted on 2026-11-23 after TEST-69 Implemented (pull request 421): 250 items, 183 Implemented, 20 Partial and 47 Planned; 22 open items are In and 45 are Out.
Recounted on 2026-11-23 after TEST-89 was added (Planned, In): 251 items, 183 Implemented, 20 Partial and 48 Planned; 23 open items are In and 45 are Out.
Recounted on 2026-11-23 from the rows after TEST-41 Implemented (pull request 426) and TEST-87 Planned (In): 252 items, 184 Implemented, 19 Partial and 49 Planned; 23 open items are In and 45 are Out.
Recounted on 2026-11-23 after TEST-88 was added as Implemented (pull request 424): 253 items, 185 Implemented, 19 Partial and 49 Planned; 23 open items are In and 45 are Out.
Recounted on 2026-11-24 from the rows with pull request 431: 253 items, 186 Implemented, 19 Partial and 48 Planned; 22 open items are In and 45 are Out.
Recounted on 2026-11-24 from the rows with pull request 427: 253 items, 187 Implemented, 19 Partial and 47 Planned; 21 open items are In and 45 are Out.
Recounted on 2026-11-24 from the rows with pull request 433: 254 items, 188 Implemented, 19 Partial and 47 Planned; 21 open items are In and 45 are Out.
Recounted on 2026-11-24 from the rows after the batch merge of pull requests 423, 427 to 430, 432 to 435, 437, 438 and 441: 258 items, 194 Implemented, 16 Partial and 48 Planned; 19 open items are In and 45 are Out.
Recounted on 2026-11-24 from the rows with pull request 409: 259 items, 195 Implemented, 17 Partial and 47 Planned; 19 open items are In and 45 are Out.
Recounted on 2026-11-24 from the rows with pull request 368: 283 items, 195 Implemented, 18 Partial and 70 Planned; 19 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 444: 284 items, 195 Implemented, 18 Partial and 71 Planned; 20 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with TEST-96: 285 items, 195 Implemented, 18 Partial and 72 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 446: 285 items, 195 Implemented, 19 Partial and 71 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 449: 285 items, 195 Implemented, 20 Partial and 70 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 451: 286 items, 196 Implemented, 20 Partial and 70 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 450: 287 items, 197 Implemented, 20 Partial and 70 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 447: 287 items, 197 Implemented, 21 Partial and 69 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 448: 287 items, 197 Implemented, 22 Partial and 68 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 453: 288 items, 198 Implemented, 22 Partial and 68 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 452: 289 items, 199 Implemented, 22 Partial and 68 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 455: 289 items, 199 Implemented, 22 Partial and 68 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 456: 289 items, 199 Implemented, 22 Partial and 68 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 458: 290 items, 199 Implemented, 22 Partial and 69 Planned; 22 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 459: 291 items, 199 Implemented, 22 Partial and 70 Planned; 23 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 460: 291 items, 199 Implemented, 22 Partial and 70 Planned; 23 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 457: 291 items, 200 Implemented, 21 Partial and 70 Planned; 22 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 461: 291 items, 201 Implemented, 21 Partial and 69 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 462: 291 items, 202 Implemented, 21 Partial and 68 Planned; 20 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 411: 291 items, 202 Implemented, 22 Partial and 67 Planned; 20 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 464: 292 items, 202 Implemented, 22 Partial and 68 Planned; 21 open items are In and 69 are Out.
Recounted on 2026-11-24 from the rows with pull request 465: 298 items, 202 Implemented, 22 Partial and 74 Planned; 22 open items are In and 74 are Out.
Recounted on 2026-11-24 from the rows with pull request 466: 305 items, 202 Implemented, 22 Partial and 81 Planned; 22 open items are In and 81 are Out.
Recounted on 2026-11-24 from the rows with pull request 467: 306 items, 203 Implemented, 22 Partial and 81 Planned; 22 open items are In and 81 are Out.
Recounted on 2026-11-24 from the rows with pull request 468: 307 items, 204 Implemented, 22 Partial and 81 Planned; 22 open items are In and 81 are Out.
Recounted on 2026-11-24 from the rows with pull request 471: 307 items, 205 Implemented, 21 Partial and 81 Planned; 21 open items are In and 81 are Out.
Recounted on 2026-11-24 from the rows with pull request 470: 307 items, 206 Implemented, 20 Partial and 81 Planned; 20 open items are In and 81 are Out.
Recounted on 2026-11-24 from the rows with pull request 476: 307 items, 207 Implemented, 20 Partial and 80 Planned; 19 open items are In and 81 are Out.
Recounted on 2026-11-24 from the rows with pull request 474: 307 items, 208 Implemented, 20 Partial and 79 Planned; 18 open items are In and 81 are Out.
Recounted on 2026-11-24 from the rows with pull request 489: 308 items, 210 Implemented, 19 Partial and 79 Planned; 17 open items are In and 81 are Out.
Recounted on 2026-11-24 from the rows with pull request 492: 308 items, 210 Implemented, 19 Partial and 79 Planned; 15 open items are In and 83 are Out.
Recounted on 2026-11-27 from the rows with pull request 495 (HOST-1 to HOST-5, design 0114): 313 items, 210 Implemented, 19 Partial and 84 Planned; 15 open items are In and 88 are Out.
Recounted on 2026-11-27 from the rows after TEST-26 and TEST-86 Implemented and TEST-103 and TEST-104 added: 315 items, 212 Implemented, 17 Partial and 86 Planned; 15 open items are In and 88 are Out.
Recounted on 2026-11-24 from the rows with pull request 496: 315 items, 212 Implemented, 17 Partial and 86 Planned; 15 open items are In and 88 are Out.
Recounted on 2026-11-29 from the rows with pull request 478 (NET-9 Partial): 315 items, 212 Implemented, 18 Partial and 85 Planned; 15 open items are In and 88 are Out.
Recounted on 2026-12-01 from the rows with pull request 481 (NET-9 stays Partial): 315 items, 212 Implemented, 18 Partial and 85 Planned; 15 open items are In and 88 are Out.
Recounted on 2026-12-02 from the rows with pull request 486 (BUG-36 Implemented, after pull request 481): 315 items, 213 Implemented, 18 Partial and 84 Planned; 15 open items are In and 87 are Out.
Recounted on 2026-12-02 from the rows with pull request 500 (TEST-103 Partial, after pull requests 481 and 486): 315 items, 213 Implemented, 19 Partial and 83 Planned; 15 open items are In and 87 are Out.
Recounted on 2026-12-02 from the rows with BUG-43 Implemented (after pull requests 486 and 500): 316 items, 214 Implemented, 19 Partial and 83 Planned; 15 open items are In and 87 are Out.
Recounted on 2026-12-02 from the rows with pull request 524 (BUG-42 Implemented, after pull request 522): 317 items, 215 Implemented, 19 Partial and 83 Planned; 15 open items are In and 87 are Out.
Recounted on 2026-12-02 from the rows with pull request 525 (TEST-105 Implemented, after pull requests 522 and 524): 318 items, 216 Implemented, 19 Partial and 83 Planned; 15 open items are In and 87 are Out.
Recounted on 2026-12-02 from the rows with pull request 513 (TEST-104 Partial, after pull request 525): 318 items, 216 Implemented, 20 Partial and 82 Planned; 15 open items are In and 87 are Out.
Recounted on 2026-12-02 from the rows with TEST-106 Implemented (after pull request 513): 319 items, 217 Implemented, 20 Partial and 82 Planned; 15 open items are In and 87 are Out.
Recounted on 2026-12-03 from the rows with TEAM-1, TEAM-2, and TEAM-3 Implemented (pull requests 475, 480, and 482, after TEST-106): 319 items, 220 Implemented, 20 Partial and 79 Planned; 15 open items are In and 84 are Out.
Recounted on 2026-12-03 from the rows with TEAM-4 Implemented (pull request 484, after pull request 482): 319 items, 221 Implemented, 20 Partial and 78 Planned; 15 open items are In and 83 are Out.
Recounted on 2026-12-03 from the rows with TEAM-5 Implemented (pull requests 483 and 485, after pull request 484): 319 items, 222 Implemented, 20 Partial and 77 Planned; 15 open items are In and 82 are Out.
Recounted on 2026-12-04 from the rows with design 0112 (TRAY-1 to TRAY-4, pull request 469, after pull request 485): 323 items, 222 Implemented, 20 Partial and 81 Planned; 15 open items are In and 86 are Out.
Recounted on 2026-12-04 from the rows with BUG-44 Implemented (pull request 526, after pull request 469): 324 items, 223 Implemented, 20 Partial and 81 Planned; 15 open items are In and 86 are Out.
Recounted on 2026-12-05 from the rows after v0.4.6..0e3f581c status sync (TOOL-1/3/4/5, NET-9, CI-2, BUG-44, BUG-46, TEST-108 Implemented; ADOPT-4, FEAT-9b, R21, TRAY-1, TRAY-4 Partial; TRAY-1..4 In): 327 items, 231 Implemented, 24 Partial and 72 Planned; 19 open items are In and 77 are Out.
Recounted on 2026-12-05 from the rows after `0e3f581c..f7bbf215` sync (`#535` TRAY-1/TRAY-4 macOS menu-bar/launchd, `#548` LINK-1 MCP relay, `#555`/`#558`/`#561`/`#567`/`#572`/`#574` ADOPT-4 guides, `#562` APP-1/R22, `#576` LLM-14, `#581`–`#583` D5 doc syncs, `#586` D6 `ox-mode` exit code; added `BUG-49`, `BUG-50`, and `BUG-51` Planned In): 330 items, 231 Implemented, 24 Partial and 75 Planned; 22 open items are In and 77 are Out.
Recounted on 2026-12-06 from the rows after `f7bbf215..dfaf88de` sync (`#584`/`#590` AX-2 Implemented, `#585` BUG-48 added Implemented, `#587` BUG-51 Implemented, `#590` APP-1 Partial, `#535` TRAY-3 macOS launchd Partial and `#594` TRAY-2 open, `#588`/`#590` ADOPT-4 guides, `#592` BUG-49 open, `#611` TEST-25 24h soak): 331 items, 234 Implemented, 25 Partial and 72 Planned; 20 open items are In and 77 are Out.
Recounted on 2026-12-06 from the rows with `UPD-1` added (`Partial | In`, [design 0118](design/0118-remote-update.md), `UPD-1a` core/Unix): 332 items, 234 Implemented, 26 Partial and 72 Planned; 21 open items are In and 77 are Out.
Recounted on 2026-12-07 from the rows with `PWR-1` to `PWR-4` added (`Planned | In`, [design 0121](design/0121-worker-sleep-resilience.md), `Q115` decided 2026-12-07): 336 items, 234 Implemented, 26 Partial and 76 Planned; 25 open items are In and 77 are Out.
Recounted on 2026-12-07 from the rows with pull request 544 (`BUG-45` Implemented, after pull request 627): 337 items, 235 Implemented, 26 Partial and 76 Planned; 25 open items are In and 77 are Out.
Recounted on 2026-12-07 from the rows after `93664f53..7310e90c` sync (`#635` PWR-1 and `#636` PWR-2 Implemented, `#594` TRAY-2 first-run join Partial, `#622`/`#623`/`#624` UPD-1a/1b/1c linked, `#591` BUG-47, `#629` BUG-52, `#628` BUG-53, and `#633` TEST-110 added Implemented; `#637` PWR-3 open): 341 items, 241 Implemented, 27 Partial and 73 Planned; 23 open items are In and 77 are Out.
Recounted on 2026-12-07 from the rows after adding `CI-3` Planned In ([design 0120](design/0120-tiered-macos-ci.md)): 342 items, 241 Implemented, 27 Partial and 74 Planned; 24 open items are In and 77 are Out.
Recounted on 2026-12-07 from the rows with `BUG-50` Implemented (`win/bug-50-ps1-unicode-encoding`): 342 items, 242 Implemented, 27 Partial and 73 Planned; 23 open items are In and 77 are Out.
Recounted on 2026-12-07 from the rows after adding `TEST-112` Planned In (`rv158_probe_result_during_master_shutdown_is_lost_and_task_reruns` rare race): 343 items, 242 Implemented, 27 Partial and 74 Planned; 24 open items are In and 77 are Out.
Recounted on 2026-12-12 from the rows after Q116 (TRAY-1 to TRAY-4 and UPD-1 moved Out; BUG-22, CI-3, BUG-49, PWR-3 and TEST-112 Implemented in `0.4.9`; PWR-4 Implemented after it, #645 and #650): 343 items, 248 Implemented, 27 Partial and 68 Planned; 13 open items are In and 82 are Out.
Recounted on 2026-12-13 from the rows after E2/E3 bookkeeping sync (marked `TEST-103` #500 Implemented per `agent-mac-ag` 8/8 CI + 20/20 local loop; added `TEST-111` #655, `TEST-113` #645, `TEST-114` #669, `TEST-115` #682, `TEST-117` #674, and `BUG-54` #663 Implemented; `TEST-116` #670 Partial In; `TEST-118`, `TEST-119`, `BUG-55`, `BUG-56` #685 open, and `BUG-57` #686 open Planned In): 355 items, 255 Implemented, 27 Partial and 73 Planned; 18 open items are In and 82 are Out.
Recounted on 2026-12-13 from the rows after WB14/WB18/WB24 (`MA16`) sync (backfilled 23 verified merged PR links; marked `TEST-104` #513, `TEST-119` #695, `BUG-57` #686, and `BUG-58` #689 Implemented; `AX-3` Partial with #440 design 0109, `AX-3a` #691 merged, and `AX-3b` #516 draft; linked `CACHE-1` #412 draft, `BUG-55` #694, `BUG-60` #696, `BUG-61` #697, `TEST-118` #690, `LV-18` `MA4` 6 fuzz targets #693, and `UPD-1` `Q111` offline signing #651 draft; added `TEST-120` to `TEST-125` and `BUG-59` to `BUG-72` Planned In): 376 items, 259 Implemented, 27 Partial and 90 Planned; 35 open items are In and 82 are Out.
Recounted on 2026-12-14 from the rows after WB29/WB31/WB34/MC3 Docs Batch 3 sync onto `0.4.10` (`#716 @ b7ecdc02`, marked `BUG-55` #694, `BUG-56` #685, `BUG-60` #696, `BUG-61` #697, `BUG-66` #703, `BUG-67` #702, `BUG-68` #701, `BUG-71` #698, `BUG-72` #700, `TEST-123` #711, `TEST-124` #714, `TEST-125` #708, `TEST-126` #712, `TEST-127` #710, `TEST-128` #713, `TEST-129` #715 Implemented; updated `UPD-1` for `#651` merged in `0.4.10`; added `TEST-126`–`TEST-132` and `BUG-73`–`BUG-124`): 435 items, 275 Implemented, 27 Partial and 133 Planned; 78 open items are In and 82 are Out.
Recounted on 2026-12-14 from the rows after WD4/WD5/WD7/MC10/V-D3/V-D4/V-D8/V-M5 Docs Batch 4 sync on `master @ 2d26edc9` (marked `TEST-118` #690, `TEST-121` #705, `BUG-122` #717, `BUG-135` #722, and `BUG-136` #719 Implemented; noted `#725` `RUSTSEC-2026-0675`; updated `LV-18` for merged `#693` `MA4`; linked open `#720`/`#721`/`#723`/`#726`/`#727`; added neutral `BUG-125`–`BUG-171` and `TEST-133` rows): 483 items, 280 Implemented, 27 Partial and 176 Planned; 121 open items are In and 82 are Out.
Recounted on 2026-12-22 from the rows with `CACHE-1`, `ECO-2` and `AX-3` marked Implemented (pull requests 412, 691 and 516, released in `v0.5.0`, `DOC-12`): 483 items, 283 Implemented, 26 Partial and 174 Planned; 118 open items are In and 82 are Out.
Recounted on 2026-12-22 from the rows after a check of every open row against GitHub (36 `BUG` rows and `TEST-120` had a merged pull request and a `CHANGELOG.md` entry but still said Planned; `TEST-122`, `TEST-130` and `TEST-133` land with this change; 29 stale "(open)" marks removed): 483 items, 323 Implemented, 26 Partial and 134 Planned; 78 open items are In and 82 are Out.
Recounted on 2026-12-22 from the rows after a review of 69 open rows whose fixes were on plain branches (27 marked Implemented with this change, 42 dropped and now Out): 483 items, 350 Implemented, 26 Partial and 107 Planned; 9 open items are In and 124 are Out.
"Pull requests" lists them by number, "(open)" marks one
that is not merged yet, and "(design)" marks a design record that builds nothing.
"Line" places an open item against the stop line of
[design 0088](design/0088-evaluation-of-2026-11-17-and-what-finished-means.md): "In" when an exit check of
its D2 names the item, or when the item fixes a defect or a test (BUG, SEC, TEST); "Out" when its D1 puts
the item outside, or when the owner placed it there (JOIN-1, SCHED-4, LV-10, PROTO-5, LAUNCH-1 to LAUNCH-5,
APP-4, APP-5 and BENCH-3 to BENCH-7, decided on 2026-11-18), or when a review dropped it (the last column then
says "dropped" and why; nobody should pick it up). An Implemented item has no value there.

| ID | Item | Priority | Size | Needs | Owner | Status | Line | Pull requests |
|---|---|---|---|---|---|---|---|---|
| INT-1 | Merge pull request 3 | P0 | S |  | Yes | Implemented |  | 3, 4 |
| INT-2 | Close superseded pull requests and branches | P0 | S | INT-1 | Yes | Implemented |  |  |
| INT-3 | Land the AEAD hardening branch | P0 | S | INT-1 | Yes | Implemented |  | 5 |
| INT-4 | Land the content-addressed file branch | P0 | M | INT-3, INT-5 | Yes | Implemented |  | 6 |
| INT-5 | Fix the review findings of pull request 6 | P0 | M | INT-3 |  | Implemented |  | 6 |
| SEC-1 | Remove `mcp --sse` | P0 | S | INT-4 |  | Implemented |  | 11 |
| SEC-2 | Make MCP refuse a remote master without a secret | P0 | S | INT-4 |  | Implemented |  | 15 |
| SEC-3 | Delete the Android stub master | P0 | M | INT-4 | D2 | Implemented |  | 13 |
| SEC-4 | Delete the plain-HTTP secret transfer | P0 | S | INT-4 | D7 | Implemented |  | 14 |
| SEC-5 | Run Python and Blender through the hardened runner | P0 | M | INT-4 |  | Implemented |  | 17 |
| SEC-6 | Restrict Agent Mesh node commands | P0 | M | INT-4 |  | Implemented |  | 25 |
| SEC-7 | Correct public route claims and redact the lease | P1 | S | INT-4 |  | Implemented |  | 12 |
| SEC-9 | Private files on Windows | P1 | S | INT-4 |  | Implemented |  | 154 |
| SEC-10 | Stop a working-directory config file from configuring `worker` and `submit` | P1 | S |  | D8 | Implemented |  | 238 (design 0070) |
| SEC-11 | Refuse instead of falling back to the elevated token under Windows isolation | P2 | S | FEAT-3 |  | Implemented |  | 256 (design 0078) |
| SEC-12 | Test and narrow the macOS isolation profile | P2 | M | FEAT-3 |  | Implemented |  | 257 (design 0033) |
| SEC-13 | Collect outputs through the descriptor that was checked | P2 | S |  |  | Implemented |  | 239 (design 0072) |
| SEC-14 | Take the `agy` chat route out of the master dashboard | P2 | S |  | D9 | Implemented |  | 237 (design 0071) |
| SEC-15 | Make the Agent Mesh launchers safe by default | P2 | S | SEC-6 |  | Implemented |  | 258 (design 0079) |
| BUG-1 | Stop hard-linking the staging cache | P0 | S | INT-4 |  | Implemented |  | 16 |
| BUG-2 | Fail a task when a declared output is missing | P0 | S | INT-4 |  | Implemented |  | 20 |
| BUG-3 | Fix the default 3D submit | P0 | S | INT-4 |  | Implemented |  | 21, 44 |
| BUG-4 | Fail only the task when a result is too large | P1 | S | INT-4 |  | Implemented |  | 18 |
| BUG-5 | Close the remaining gaps in the blob store and cache | P1 | M | INT-4 |  | Implemented |  | 26 |
| BUG-18 | Resolve bare commands under Windows isolation against `System32` before `Git\usr\bin` | P1 | S | FEAT-3 |  | Implemented |  | 204 (design 0055) |
| BUG-19 | Bound the data-lane backlog of a QUIC worker session | P1 | S |  |  | Implemented |  | 236 (design 0069) |
| BUG-20 | Keep one slow worker from stalling every dispatch | P1 | M |  |  | Implemented |  | 241 (design 0075) |
| BUG-21 | Resolve relative staged executables against the task working directory on Windows | P1 | S | FEAT-3 |  | Implemented |  | 251 (design 0077) |
| 3D-1 | Stop reporting the stub as TripoSR | P0 | S | INT-4 | D3 | Implemented |  | 22, 46 |
| TEST-1 | Gate host-bound tests | P1 | M | INT-4 |  | Implemented |  | 51 |
| TEST-2 | Isolate tests from the host battery | P1 | M | INT-4 |  | Implemented |  | 76 |
| TEST-3 | Repair stale, starved and flaky tests | P1 | M | TEST-1 |  | Implemented |  | 39 |
| TEST-4 | Stop tests from reading the real home directory | P1 | S | INT-4 |  | Implemented |  | 29, 112 |
| TEST-5 | Register or delete the orphan Rust test | P1 | S | INT-4 |  | Implemented |  | 19 |
| TEST-6 | Extend CI to the full suite | P1 | M | TEST-1, TEST-2, TEST-3, TEST-4 |  | Implemented |  | 67, 124 |
| TEST-7 | Run or delete the orphan Python tests | P2 | M | INT-4 |  | Implemented |  | 55, 66 |
| TEST-19 | Fix flaky required tests | P1 | S | TEST-3 |  | Implemented |  | 161 |
| TEST-20 | Fix Windows disconnect stress timeouts | P1 | S | TEST-19 |  | Implemented |  | 181 |
| TEST-22 | Ignore UUID and metric `4090` tokens in `workflow_modes_test` | P1 | S | TEST-19 |  | Implemented |  | 200 |
| TEST-21 | Fix Windows `m6_challenger_1_stress` and `test_sec6_mesh_sandbox` flakes | P1 | S | TEST-20 |  | Implemented |  | 198 |
| TEST-23 | Find why `master_restart_recovery` loses `out.txt` on Windows | P1 | M | FEAT-1 |  | Implemented |  | 305, 357 |
| TEST-24 | Test large transfers between machines | P2 | M | BENCH-1 | Yes | Partial | Out | 374, (design 0065) |
| TEST-25 | Run a cluster for 24 hours under load and faults | P2 | L | TEST-24 | Yes | Partial | Out | 499, 611, (design 0065) |
| TEST-26 | Run short versions of TEST-24 and TEST-25 on a schedule in CI | P3 | S | TEST-24, TEST-25 |  | Implemented |  | 382, (design 0065) |
| TEST-27 | Find why the `mesh_auth` slow-consumer test times out on macOS | P2 | S | |  | Implemented |  | 263, 303 |
| TEST-28 | Make the group-commit timing test meaningful on slow runners | P1 | S |  |  | Implemented |  | 265 |
| TEST-29 | Find why `workspace tests (windows-latest)` loses its runner at 60 minutes | P1 | M |  |  | Implemented |  | 283, 358 |
| TEST-30 | Stop `test_agent_bridge.py` from depending on the host's open ports | P2 | S |  |  | Implemented |  | 263 |
| TEST-31 | Remove the race in the detached-grandchild Blender probe test | P2 | S |  |  | Implemented |  | 265, 363 |
| TEST-32 | Make the cancel-during-upload worker test independent of `NoDefaultCurrentDirectoryInExePath` | P2 | S |  |  | Implemented |  | 267 |
| TEST-33 | Make the worker-churn stress test deterministic on Windows | P2 | S |  |  | Implemented |  | 286, 289 |
| TEST-34 | Show and fix the Agent Mesh simulation Suite 2 failure on macOS | P2 | S |  |  | Implemented |  | 277 |
| TEST-35 | Make the `switch_role` launcher test stable on macOS | P3 | S |  |  | Implemented |  | 277, 338 |
| TEST-36 | Remove the 50 ms bound from the symlink-chain manifest test | P2 | S |  |  | Implemented |  | 276 |
| TEST-37 | Remove the 100 ms window from the port-file reader test | P2 | S |  |  | Implemented |  | 276 |
| TEST-38 | Remove the 800 ms window from the re-dispatched task id test | P2 | S |  |  | Implemented |  | 276 |
| TEST-39 | Wait for the `--no-shell` mesh node to register before calling it | P2 | S |  |  | Implemented |  | 278 |
| TEST-40 | Wait for each payload in the Agent Mesh large-payload test | P2 | S |  |  | Implemented |  | 278 |
| TEST-41 | Find why a task finished during master shutdown can run twice | P1 | M |  |  | Implemented |  | 288, 359, 363, 09c3accd, 419, 420, 426 |
| TEST-42 | Make the reaper boundary test independent of scheduler delay | P2 | S |  |  | Implemented |  | 302 |
| TEST-43 | Show and fix the late dashboard port file of the in-process dev cluster test | P2 | S |  |  | Implemented |  | 307 |
| TEST-44 | Remove the 1.5x wall-clock cap from the speed-aware batch test | P2 | S |  |  | Implemented |  | 304 |
| TEST-45 | Keep the second worker of the reaper failover stress test alive | P2 | S |  |  | Implemented |  | 308 |
| TEST-46 | Remove the 100 ms bound from the failover latency stress test | P2 | S |  |  | Implemented |  | 309 |
| TEST-47 | Count only this test's handles in the capability-detection leak test | P2 | S |  |  | Implemented |  | 310 |
| TEST-48 | Give each Android bridge test its own worker state | P2 | S |  |  | Implemented |  | 300 |
| TEST-49 | Wait for the master by condition in the sched2 runtime test | P2 | S |  |  | Implemented |  | 301 |
| TEST-50 | Wait for the dashboard banner lines before asserting in cli_dashboard_policy_e2e | P2 | S |  |  | Implemented |  | 315 |
| TEST-51 | Let the run_master unit tests pick their own port instead of bind-and-drop | P2 | S |  |  | Implemented |  | 318 |
| TEST-52 | Let the remaining tests pick ports through the process that binds them, not bind-and-drop | P2 | S |  |  | Implemented |  | 320, 364 |
| TEST-53 | Wait by condition in the oversized task result worker test | P2 | S |  |  | Implemented |  | 327 |
| TEST-54 | Wait by condition in the mapreduce parallelism test | P2 | S |  |  | Implemented |  | 333 |
| TEST-55 | Windows Home: sandbox s1 grant test without the Remote Desktop Users group | P2 | S |  |  | Implemented |  | 356 |
| TEST-56 | Cut the time of `workspace tests (windows-latest)` without losing coverage | P1 | S | TEST-29 |  | Implemented |  | 361 |
| TEST-58 | Find why the keep_sandboxes sweep test fails on macOS | P2 | S |  |  | Implemented |  | 366 |
| TEST-57 | m2 capability stress test: wait for reconnects by condition, not a fixed 1.8 s window | P2 | S |  |  | Implemented |  | 365 |
| TEST-59 | Zero-duration task test: drop the 100 ms wall-clock window | P2 | S |  |  | Implemented |  | 365 |
| TEST-60 | Windows: worker client::tests time out at 5 s under parallel load | P2 | S |  |  | Implemented |  | 378 |
| TEST-63 | master_limits_and_scheduling: prove MapReduce concurrency with a barrier instead of a 7 s window | P2 | S |  |  | Implemented |  | 389 |
| TEST-62 | blob_transfer_e2e: print CLI submit output on failure and harden loaded timeouts | P2 | S |  |  | Implemented |  | 390 |
| TEST-64 | worker lib process_tree_tests: wait for partial stdout by condition before cancelling | P2 | S |  |  | Implemented |  | 388 |
| TEST-65 | test_sec5_hardened_runner: condition waits for short-task pipe EOF and setsid survivor kill | P2 | S |  |  | Implemented |  | 388 |
| TEST-66 | worker_cluster_auth: drop wall-clock upper bounds on handshake timeout and shutdown tests | P2 | S |  |  | Implemented |  | 387 |
| TEST-61 | macOS: hard-link isolation test control printed empty stdout | P2 | S |  |  | Implemented |  | 392 |
| TEST-67 | Campaign driver tests flake on Windows log appends and macOS 0.2 s submit timeout | P1 | S |  |  | Implemented |  | 394 |
| TEST-79 | scale1_simulated_worker: widen 5-20 s burst, reconnect, and drain deadlines to 60 s | P2 | S |  |  | Implemented |  | 401 |
| TEST-78 | rendezvous_discovery_e2e: widen 10-30 s command and registration deadlines to 60 s | P2 | S |  |  | Implemented |  | 400 |
| TEST-74 | m5_challenger_2_stress: wait 60 s for reduce Running on w1 and use TEST-54 MapReduce timeouts | P2 | S |  |  | Implemented |  | 398 |
| TEST-77 | e2e_cluster: widen 3-5 s worker and wait_task deadlines to 60 s | P2 | S |  |  | Implemented |  | 399 |
| TEST-73 | m4_scheduling: prove batch concurrency with a barrier and drop 1.2 s / 1.5 s wall-clock windows | P2 | S |  |  | Implemented |  | 397 |
| TEST-68 | gpu_wgpu_compute_test: replace short 3-8 s waits with 60 s condition deadlines | P2 | S |  |  | Implemented |  | 396 |
| TEST-69 | Windows AppContainer isolation tests wait too briefly under load | P1 | S |  |  | Implemented |  | 403, 421 |
| TEST-80 | test_sec5_hardened_runner: drop 5 s wall-clock upper bounds in oversized sparse output test | P2 | S |  |  | Implemented |  | 402 |
| TEST-81 | Test masters keep 85 % host-CPU backpressure, stalling queued tasks under load | P1 | M |  |  | Implemented |  | 404 |
| TEST-82 | `rusty_grid_worker`: replace wall-clock upper bounds and bound `scale1` status queries | P2 | M |  |  | Implemented |  | 405 |
| TEST-83 | Replace wall-clock upper bounds in master and core tests with structural proofs and 60 s hang guards | P2 | M |  |  | Implemented |  | 406 |
| TEST-84 | Replace wall-clock upper bounds in `android_bridge`, `cli`, `agent_mesh`, and Python tests with structural checks and 60 s guards | P2 | M |  |  | Implemented |  | 407 |
| TEST-85 | Windows: the `submit --type compile` runtime test times out after 60 s | P1 | S |  |  | Implemented |  | 417, 430 |
| TEST-86 | macOS: `shard` tests stall for 60 s when run beside other shard tests | P1 | S | BUG-35 |  | Implemented |  | 418, 409 |
| TEST-87 | macOS: worker portal loopback test fails when its LAN-side bind finds the port in use | P2 | S |  |  | Implemented |  | 429 |
| TEST-88 | Windows: worker tests open console windows and leave `PING.EXE` running | P2 | S |  |  | Implemented |  | 424 |
| TEST-89 | macOS: `test_wave3_e2e.py` worker does not reach `state:connected` within 15 s | P2 | S |  |  | Implemented |  | 425, 427 |
| TEST-93 | macOS CI (`run 45261621774`): `m2_challenger_1_stress` QUIC heartbeat `avg_latency < 50 ms` wall-clock bound fails under saturation | P1 | S |  |  | Implemented |  | (unlanded claim `TEST-70`) |
| TEST-90 | Linux: scheduled endurance soak fails because `workspaces-w0` is created with mode `0755` instead of `0700` | P2 | S |  |  | Implemented |  | 428, 448, 489 |
| TEST-91 | Windows case PC: S9 real GPU stability and VRAM routing record | P2 | M | FEAT-9a |  | Implemented |  | 434 |
| TEST-94 | `rusty_grid_cli --lib`: parallel env-var race between `runtime_tests` (`RUSTY_GRID_WIRE_CODEC=xml`) and `test_resolve_no_battery` | P2 | S |  |  | Implemented |  | 441 |
| TEST-92 | Preserve `RUSTUP_HOME` and `CARGO_HOME` in isolated E2E harnesses to prevent 3 s `cargo`/`rustc` probe timeouts | P2 | S |  |  | Implemented |  | 433 |
| TEST-95 | CI: `tests/test_wave3_e2e.py` fake nextest/blender `.pid` writes are non-atomic and raise empty-file `ValueError` under `--fail-fast` | P2 | S |  |  | Implemented |  | 444, 447, 470 |
| TEST-96 | CI: `agent_mesh` `client::tests::test_corrupt_and_multi_chunk_data_delivery` times out (`Elapsed`) waiting 5 s for the multi-chunk `DeliveryAck` on master | P2 | S |  |  | Implemented |  | 449, 455 |
| TEST-98 | Scope `revoke-isolation-acls.ps1` worker detection in isolated `test_launcher_scripts.py` runs | P2 | S |  |  | Implemented |  | 451 |
| TEST-97 | Isolate `test_agent_bridge.py` from host Windows `G:\` / `H:\` / `D:\` Google Drive discovery | P2 | S |  |  | Implemented |  | 450 |
| TEST-99 | Windows: 8 `rusty_grid_master` `members`/`registry` unit tests pass `tempfile::tempdir()` directly to `MemberStore::load_from_dir` and fail when `%TEMP%` has foreign ACEs | P2 | S |  |  | Implemented |  | 459, 462 |
| TEST-101 | Make `rusty_grid_core` `cluster_auth::tests::default_path_lives_under_home` independent of caller `OXIDESWARM_HOME` | P2 | S |  |  | Implemented |  | 468 |
| TEST-100 | CI `endurance (loopback)`: `endurance.py soak` fails in `run_soak` with `AttributeError: 'SoakCluster' object has no attribute 'leftover_pids'` | P1 | S | TEST-26 |  | Implemented |  | 467 |
| TEST-102 | CI `endurance (loopback)`: `4_probe_p99` fails on shared-runner single-sample jitter (`67.4 -> 330.9 ms` across `14`/`16` probes) | P1 | S | TEST-26 |  | Implemented |  | 489 |
| TEST-103 | CI `endurance (loopback)`: `4_probe_p99` still fails after TEST-102 on two isolated `~400 ms` probes among `160` late probes | P2 | S | TEST-102 |  | Implemented |  | 500 |
| TEST-104 | Windows CI: `test_a_task_cannot_signal_or_inspect_foreign_processes` gets no output from its PowerShell task within the capped `35 s` | P2 | S | TEST-69 |  | Implemented |  | 513 |
| TEST-105 | Windows: 8 `e2e_opaque_suite` speed-calibration and repeatable-straggler tests flake under parallel load | P2 | S |  |  | Implemented |  | 525 |
| TEST-106 | Endurance soak: probe and output `submit --wait` omit `--wait-secs` and time out at `65 s` during simultaneous `worker_kill` + `link_cut` + `queue_burst` | P2 | S | BUG-36, TEST-25 |  | Implemented |  | 537 |
| TEST-108 | Loopback `reqwest` test clients inherit `HTTP_PROXY` when `NO_PROXY` is unset, failing local `cargo test` and `oxideswarm verify` runs | P2 | S |  |  | Implemented |  | 554 |
| TEST-110 | Guard MCP and CLI `connect_master` tests with `RwLock` `test_env_lock` against `RUSTY_GRID_WIRE_CODEC` env-var race | P2 | S |  |  | Implemented |  | 633 |
| TEST-111 | Raise tight 1-3 s group-commit waiter timeouts in master `persistence_tests` under Windows CI | P2 | S |  |  | Implemented |  | 655 |
| TEST-112 | Rare race in `master_restart_recovery::rv158_probe_result_during_master_shutdown_is_lost_and_task_reruns` (`runs=2` in 1/12 rounds on `ubuntu-latest`) | P2 | S |  |  | Implemented |  | 659 |
| TEST-113 | `pwr3_did_wake` tests send `DidWake` before worker finishes `perform_handshake` (`HandshakeSelect` swallows `DidWake`) | P2 | S | PWR-3 |  | Implemented |  | 645 |
| TEST-114 | `update::verify` test mutates process `PATH`, breaking parallel `plan::tests` `git` calls | P1 | S |  |  | Implemented |  | 669 |
| TEST-115 | `pwr3_will_sleep_and_did_wake_during_backoff_pauses_then_reconnects_immediately` ephemeral port theft on reserved port | P2 | S | PWR-3 |  | Implemented |  | 682 |
| TEST-116 | Q108 Run 2 `ubuntu-latest` flake: `e2e_opaque_suite::s1_local_cluster_task_and_dashboard_telemetry_e2e` `doctor --json` exit 1 (`oxj` hid stdout and service logs) | P2 | S |  |  | Partial | In | 670, 713 (root cause fixed) |
| TEST-117 | `tests/update_e2e.rs` Linux `ETXTBSY` (`ExecutableFileBusy`) race on freshly written fake binary exec | P2 | S | UPD-1 |  | Implemented |  | 674 |
| TEST-118 | `tests/test_launcher_scripts.py`: `test_switch_role_master_flow_and_tracked_stop` sequential `free_port()` calls allow ephemeral port collision (CI run `48093692064`) | P2 | S |  |  | Implemented |  | 690 |
| TEST-119 | `crates/worker/tests/test_feat5_process_checkpoints.rs`: `test_feat5_graceful_worker_shutdown_flushes_final_checkpoint` single-shot `master.get_checkpoint` race after worker drain (CI run `48093692064`) | P2 | S | FEAT-5 |  | Implemented |  | 695 |
| TEST-120 | `tests/update_e2e.rs:304` Linux `ETXTBSY` (`os error 26`) in `crates/cli/src/update/extract.rs:101` staged binary `--version` probe (master run `49088350199`) | P2 | S | UPD-1 |  | Implemented |  | 709 |
| TEST-121 | Windows `e2e_opaque_suite` `Service::drop` orphans `CREATE_SUSPENDED` worker child holding pipes open forever | P2 | S |  |  | Implemented |  | 705 |
| TEST-122 | Retry transient Linux `ETXTBSY` in `crates/cli/src/update/verify.rs::maybe_verify_gh_attestation_with` and `crates/worker/src/gen3d/runner.rs::probe_python` (`MA15` audit) | P2 | S | TEST-120 |  | Implemented |  | c8b12088 |
| TEST-123 | Windows `tests/m6_challenger_1_stress.rs::test_adversarial_rapid_concurrent_cancel_storm_30_tasks` 45-minute CI hang (runs `47629442860` & `47880291601`, `WA13` census) | P2 | S |  |  | Implemented |  | 711 |
| TEST-124 | Windows `crates/agent_mesh/tests/mesh_data_delivery.rs::test_corrupt_checksum_nack_and_binary_bytes_e2e` `5000 ms` ACK timeout on `push:master` `47703595054` (`WA13` census) | P2 | S |  |  | Implemented |  | 714 |
| TEST-125 | Linux debug `cli_app::tests::test_run_cli_registers_mode_runner_hook` `2 MiB` stack overflow on subcommand additions (runs `47721811291` `#488` & `49099484405` `#516`, `WA13` census) | P2 | S |  |  | Implemented |  | 708 |
| TEST-126 | Parallel `discovery_port_e2e` tests collide on shared UDP discovery ports; allocate distinct ephemeral ports per test | P2 | S |  |  | Implemented |  | 712 |
| TEST-127 | `crates/core/src/discovery.rs` UDP discovery test overflows `u16` on high ephemeral port (`port + N`) | P2 | S |  |  | Implemented |  | 710 |
| TEST-128 | Master `GetTaskResult` snapshots status and result under separate locks, causing transient missing-result reads (`mcp_server_e2e` flake) | P1 | S |  |  | Implemented |  | 713 |
| TEST-129 | Guard `crates/cli/src/pair.rs` tests with `test_env_lock::lock_read_async` against concurrent `RUSTY_GRID_WIRE_CODEC` mutations | P2 | S | TEST-110 |  | Implemented |  | 715 |
| TEST-130 | Serialize environment-mutating tests in `tests/m1_3d_adversarial_stress.rs` under an exclusive lock with RAII restoration | P2 | S |  |  | Implemented |  | 67b88cd4 |
| TEST-131 | Add focused error-path regression tests for untested branches in `crates/core/src/{protocol,blob_transfer,cluster_auth}.rs` | P2 | S |  |  | Implemented |  | batch of 2026-12-22 |
| TEST-132 | Add focused error-path regression tests for untested snapshot, journal, directory, and closed-store branches in `crates/master/src/store.rs` | P2 | S |  |  | Implemented |  | batch of 2026-12-22 |
| TEST-133 | Windows CI flake in `crates/android_bridge/src/lib.rs::test_concurrent_start_calls_start_only_one_worker` (`2.0 s` connect poll, run `49381381611`); widen poll loops to `30 s` `Instant` deadlines | P2 | S |  |  | Implemented |  | e59c6e9b |
| DOC-1 | Correct false status claims | P1 | M | INT-4 |  | Implemented |  | 60 |
| DOC-2 | Remove unbacked performance numbers | P1 | S | INT-4 |  | Implemented |  | 61 |
| DOC-3 | Align design records with the code | P1 | M | INT-4 |  | Implemented |  | 68 |
| DOC-4 | Complete the CLI and environment reference | P2 | M | INT-4 |  | Implemented |  | 69 |
| DOC-5 | Document the 3D subsystem | P2 | S | 3D-1 |  | Implemented |  | 70 |
| DOC-6 | Correct the minimum Rust version | P1 | S | INT-4 |  | Implemented |  | 56 |
| DOC-7 | Add an MCP client setup guide | P2 | S | SEC-2 |  | Implemented |  | 32 |
| DOC-8 | Update `CLAUDE.md` and `SECURITY.md` for Windows isolation | P1 | S | FEAT-3 |  | Implemented |  | 196 |
| DOC-9 | Correct the statuses and statements that the audit found wrong | P1 | M |  |  | Implemented |  | 234 |
| DOC-10 | Keep one roadmap | P2 | S | DOC-9 | Yes | Implemented |  | 235 |
| REL-1 | Restore the Apache licence text | P0 | S |  |  | Implemented |  | 8, 82 |
| REL-2 | Remove owner data from tracked files | P1 | M | INT-4 | D5 | Implemented |  | 74 |
| REL-3 | Small repository hygiene | P2 | S | INT-4 |  | Implemented |  | 71 |
| CLI-1 | Add `cancel` and `result` commands | P1 | M | INT-4 |  | Implemented |  | 30, 47 |
| LOG-1 | Close P2P client endpoints cleanly and send client logs to stderr | P1 | S | FEAT-4 |  | Implemented |  | 194 |
| MCP-1 | Make the MCP server concurrent, with deadlines | P1 | M | SEC-2 |  | Implemented |  | 31, 41 |
| MCP-2 | Return outputs safely to an LLM | P1 | M | MCP-1 |  | Implemented |  | 62 |
| MCP-3 | Correct JSON-RPC and argument handling | P2 | S | MCP-1 |  | Implemented |  | 97 |
| SCHED-1 | Respect `--max-concurrency` on the master | P1 | S | INT-4 |  | Implemented |  | 34, 38 |
| SCHED-2 | Wire or delete dead flags | P1 | M | INT-4 |  | Implemented |  | 78 |
| SCHED-3 | Give impossible tasks an outcome | P2 | S | INT-4 |  | Implemented |  | 96, 107 |
| MOB-1 | Fix the adaptive keepalive | P1 | S | INT-4 |  | Implemented |  | 98 |
| MOB-2 | Keep thermal state on the master | P1 | M | INT-4 |  | Implemented |  | 99 |
| MOB-3 | Do not charge evacuation to retry budgets | P2 | S | INT-4 |  | Implemented |  | 108 |
| 3D-2 | Wire VRAM and Blender routing | P2 | M | BUG-3 |  | Implemented |  | 414, (design 0105) |
| 3D-3 | Make AutoRig options real or refuse them | P2 | M | SEC-5 |  | Implemented |  | 414, (design 0106) |
| MR-1 | Let a CLI user ship a mapper and reducer | P2 | S | INT-4 |  | Implemented |  | 33 |
| MESH-1 | Make `wss://` work in the Rust mesh client | P2 | S | INT-4 |  | Implemented |  | 94 |
| MESH-2 | Deliver mesh data to a consumer | P2 | M | INT-4 |  | Implemented |  | 413, 422, ea3b5e0c, 85a53f71, 36a2d647 |
| MESH-3 | Attach the bridge to a running master | P2 | M | INT-4 |  | Implemented |  | 114, 132, (design 0104) |
| MODE-1 | Make `ox-mode` report only what happened | P2 | M | INT-4 |  | Implemented |  | 92 |
| BRIDGE-1 | Repair `agent_bridge.py diagnose` | P2 | S | SEC-4 |  | Implemented |  | 77 |
| AND-1 | Make the Android app build | P1 | M | SEC-3 | Yes | Planned | Out |  |
| AND-2 | Keep the master across restarts | P2 | M | AND-1 | Yes | Planned | Out |  |
| AND-3 | Wire pre-sleep evacuation | P2 | M | AND-1 | Yes | Planned | Out |  |
| AND-4 | Report real worker status | P2 | M | AND-1 | Yes | Planned | Out |  |
| AND-5 | Stop the Android worker without blocking the calling thread, and build the bridge in CI | P2 | S | SEC-3 |  | Implemented |  | 240 (design 0073) |
| FEAT-1 | Master durability | P1 | L | TEST-6 |  | Implemented |  | 122 (design), 129, 141, 147, 158, 167 |
| FEAT-2 | Containment after a worker crash | P1 | L | SEC-5 |  | Implemented |  | 123 |
| FEAT-3 | OS-level task isolation | P2 | L | SEC-5 |  | Implemented |  | 117 (design), 133, 150, 152 |
| FEAT-3d | cargo under Windows isolation | P2 | M | FEAT-3 |  | Implemented |  | 183 |
| FEAT-4 | Remote workspaces for coding agents | P1 | L | MCP-2 |  | Implemented |  | 105 (design), 157, 156, 164, 166, 160, 165, 168, 170, 176, 174, 177, 186 |
| FEAT-5 | Checkpoints for process tasks | P3 | L | FEAT-1 |  | Implemented |  | 413, 422, (design 0102), a8a51357, 06302c06, 27cf8453 |
| FEAT-6 | Refuse the master-role claim (failover itself is SCALE-4) | P3 | L | FEAT-1 | D1 | Implemented |  | 81 |
| FEAT-7 | Usable rendezvous discovery | P3 | M | INT-4 |  | Implemented |  | (design 0066), 224 |
| FEAT-8 | Real protocol versioning | P2 | M | INT-4 |  | Implemented |  | 40, 110, 120 |
| FEAT-9 | GPU workloads beyond the benchmark | P3 | L | INT-4 | D6 | Implemented |  | 232 (`FEAT-9a`, design 0068) |
| FEAT-10 | Compile crates with cargo | P3 | M | INT-4 |  | Implemented |  | 165 |
| FEAT-11 | Remove dead code and split large modules | P3 | L | TEST-6 |  | Implemented |  | 118 (design), 125, 126, 127, 131 |
| MAINT-1 | Split the six largest source files and cap file size in CI | P2 | L | FEAT-11 |  | Implemented |  | 211, 212, 230, 231, 242, 249, 250, 253, 259 |
| CACHE-1 | Reuse the result of an identical task | P2 | L | FEAT-1 |  | Implemented |  | 412 |
| REAPI-1 | Serve the blob store as a Remote Execution API cache | P3 | L | CACHE-1 | Yes | Planned | Out |  |
| REL-4 | Release workflow and install path | P2 | M | TEST-6 | D4 | Implemented |  | 155 |
| REL-5 | Contributor and security files | P3 | S | REL-1 |  | Implemented |  | 75 |
| JOIN-1 | Join a machine with one token | P2 | M |  |  | Partial | Out | 163 |
| LINK-1 | Show whether each link is direct or relayed | P2 | M |  | Yes | Partial | In | 159, 173, 548 |
| BENCH-1 | Publish benchmarks with the scripts that measured them | P2 | M |  |  | Implemented |  | 162, 175, 187, 189 |
| ENROLL-1 | A key per machine, invites and revocation | P1 | L | JOIN-1 |  | Partial | In | (design 0051), 190, 201, 328 |
| JOIN-2 | Join on a LAN with a short code | P2 | M | ENROLL-1 |  | Implemented |  | (design 0052), 221 |
| USB-1 | Set up machines from a USB stick | P2 | M | ENROLL-1, REL-4 |  | Partial | In | (design 0053), 185, 195, 207, 228, 541 |
| TOOL-1 | Probe `python`; `--toolset` kits and a pinned private Python in the Windows USB kit | P2 | M | USB-1 |  | Implemented |  | 477, 479, (design 0110) |
| TOOL-3 | Private Rust GNU toolchain in the Windows USB kit | P2 | M | TOOL-1 |  | Implemented |  | 479, (design 0110) |
| TOOL-5 | Private MinGW-w64 C toolchain in the Windows USB kit, so crates that compile C build | P2 | M | TOOL-3 |  | Implemented |  | 479, (design 0110) |
| TOOL-4 | Private MinGit in the Windows USB kit | P3 | S | TOOL-1 |  | Implemented |  | 479, (design 0110) |
| TOOL-2 | Tool packs: portable tools delivered to workers as cached blobs | P2 | L | TOOL-1 |  | Planned | Out | (design 0110) |
| USB-2 | Opt-in Windows isolation in the USB kit | P2 | S | USB-1, FEAT-3d |  | Implemented |  | 204 (design 0055) |
| USB-3 | Keep the Windows USB install folder apart from the default workspace root | P2 | S | USB-1, W2 |  | Implemented |  | 226 |
| USB-4 | Size the kit's task slots to the machine's fast cores | P2 | S | USB-1 |  | Implemented |  | 209, 207, 210 |
| SCALE-1 | Load harness with simulated workers | P2 | L | BENCH-1 |  | Implemented |  | 222, (design 0050) |
| SCALE-2 | Scheduler and queue at scale | P2 | L | SCALE-1 |  | Implemented |  | 227, (design 0050) |
| SCHED-4 | Place tasks by measured worker speed and re-run stragglers | P2 | L | SCHED-1 |  | Partial | Out | 214, (design 0060) |
| SCHED-5 | Tell the user why a queued task waits when every eligible worker is above max_host_cpu_pct | P2 | M |  |  | Implemented |  | 410, (design 0099) |
| SCALE-3 | Worker-to-worker blob distribution | P2 | L | SCALE-1 |  | Planned | Out |  |
| SCALE-4 | Master high availability | P2 | L | SCALE-1, FEAT-1 |  | Planned | Out |  |
| SCALE-5 | Autoscaling providers | P3 | L | SCALE-1, JOIN-1 |  | Planned | Out |  |
| SCALE-6 | Multi-site federation | P3 | L | SCALE-2, SCALE-3, SCALE-4 |  | Planned | Out |  |
| ECO-1 | Remote Execution API compatibility | P3 | L | REAPI-1, ECO-2 |  | Planned | Out |  |
| ECO-2 | Action cache (is CACHE-1) | P2 | L | FEAT-1 |  | Implemented |  | 412 |
| ECO-3 | Multi-tenancy and quotas | P2 | L | SCALE-1 |  | Planned | Out |  |
| ECO-4 | Observability: metrics and traces | P2 | M |  |  | Implemented |  | (design 0050), 225 |
| ECO-5 | Packaging for package managers and containers | P2 | M | REL-4 | Yes | Planned | Out |  |
| ECO-6 | Client SDKs and a versioned public API | P3 | L | FEAT-8 |  | Planned | Out | 518, (design 0115) |
| ECO-7 | Integrations for coding agents and CI | P2 | M | DOC-7 |  | Planned | Out |  |
| ECO-8 | Documentation site and community | P3 | M | REL-5 | Yes | Planned | Out |  |
| NET-1 | WebAssembly task type with limits and a deterministic mode | P3 | L | ENROLL-1 | Yes | Planned | Out | (design 0054) |
| NET-2 | Federation and signed credit accounting between clusters | P3 | L | SCALE-6 | Yes | Planned | Out | (design 0054) |
| NET-3 | Result verification: redundancy, spot checks, reputation | P3 | L | NET-1 |  | Planned | Out | (design 0054) |
| NET-4 | Contributor controls: opt-in, caps, stop switch, task-class policy | P3 | M | NET-1 |  | Planned | Out | (design 0054) |
| NET-5 | Lightweight VM sandboxes on Linux, macOS and Windows | P3 | L | NET-3 |  | Planned | Out | (design 0054) |
| NET-6 | Distributed directory of offers over iroh | P3 | L | NET-2 |  | Planned | Out | (design 0054) |
| NET-7 | Open protocol specification, conformance tests and a steward | P3 | L | NET-6 | Yes | Planned | Out | (design 0054) |
| NET-8 | Trusted execution environments for confidential tasks | P3 | L | NET-5 |  | Planned | Out | (design 0054) |
| LV-1 | Fuzz targets for the parsers of untrusted bytes (first targets) | P1 | M |  |  | Implemented |  | 270, (design 0058) |
| LV-5 | Supply chain: dependency policy, release provenance, outside checklist | P2 | M | REL-4 | Yes | Partial | In | 342, 547, 549, (design 0058) |
| LV-10 | Citation file and a DOI per release | P2 | S | REL-4 | Yes | Partial | Out | 410, (design 0058) |
| LV-14 | Governance files and a licence that GitHub detects | P2 | S | REL-5 | Yes | Partial | In | 545, (design 0058) |
| PROTO-1 | The release-train rule for wire changes | P1 | S |  |  | Implemented |  | 262, (design 0076) |
| PROTO-2 | A CI job that runs the newest release against the pull request's build | P1 | M | PROTO-1, REL-6 |  | Implemented |  | 269, (design 0076) |
| PROTO-3 | An extension slot for optional wire fields | P1 | L | PROTO-1 |  | Implemented |  | (pull request 272), (design 0082) |
| PROTO-4 | A one-version compatibility window | P1 | L | PROTO-3 |  | Implemented |  | (pull request 274), (design 0083) |
| PROTO-5 | Keep a skew job against the release one protocol back (pinned) | P2 | M | PROTO-4 |  | Partial | Out | 410, (design 0083) |
| SEC-16 | Find what put a full-control entry for an unknown capability on `AppData` | P2 | S |  | Yes | Implemented |  | 358 |
| SEC-17 | Windows workspace root: refuse a reparse point in any folder between home and the root, and hard-linked marker or lock files | P2 | S | BUG-32 |  | Implemented |  | 360 |
| SEC-18 | Windows workspace root: check every entry the DACL rewrite reaches, write the DACL through a handle, and tests that prove each walk | P2 | S | SEC-17 |  | Implemented |  | 372 |
| BUG-22 | Count cancelled tasks apart from failed tasks in `status --json` | P3 | S |  |  | Implemented |  | 386, Q116 |
| BUG-23 | Stop the Windows master gracefully in `oxctl.ps1` | P2 | S |  |  | Implemented |  | 282 |
| BUG-24 | Let a master restart with `--state-dir` on a file system without permissions | P2 | S |  |  | Implemented |  | 284 |
| BUG-25 | Hand a task back to the master when the worker's sandbox base is unusable at assignment | P2 | S |  |  | Implemented |  | 299 |
| BUG-26 | Keep the `ox-mode dev cluster` master off the default discovery port | P3 | S |  |  | Implemented |  | 311 |
| BUG-27 | Compute the result acknowledgement token only when result resume is on | P3 | S |  |  | Implemented |  | 332 |
| BUG-28 | Refuse a P2P ticket passed to `worker --master` with a `--p2p-ticket` hint | P2 | S |  |  | Implemented |  | 334 |
| BUG-29 | Offer in the USB installer's folder menu only drives whose root the install accepts | P2 | S |  |  | Implemented |  | 341 |
| BUG-30 | Let the USB uninstaller remove an install from a kit older than the workspaces marker | P2 | S |  |  | Implemented |  | 341 |
| BUG-31 | Report a USB-kit worker that stops after its start, with its log, and keep that log | P2 | S |  |  | Implemented |  | 341 |
| BUG-32 | Allow the USB kit's workspace root under `-Isolation fs` | P2 | S |  |  | Implemented |  | 352 |
| BUG-33 | macOS: the lifeline supervisor closes descriptors one by one up to the soft limit for every task | P2 | S |  |  | Implemented |  | 367 |
| BUG-34 | Clean up leftover blob-cache `.part` files of a killed worker without breaking shared sandbox bases | P2 | S |  |  | Implemented |  | 391 |
| BUG-35 | macOS: concurrent Command::spawn() calls outside process_tree can inherit unrelated pipes before FD_CLOEXEC | P1 | M |  |  | Implemented |  | 409 |
| CLI-2 | Add a flag to move or disable the UDP discovery beacon | P3 | S |  |  | Implemented |  | 275 |
| CI-1 | Keep runs for pushes on `master` from ending red or cancelled without a failing test | P1 | S |  |  | Implemented |  | (design 0088; PR 306) |
| CI-2 | Cut macOS CI load with fail-closed docs-only filter, PR Darwin release gate, folded macOS launcher scripts, and aggregate `ci required` check | P2 | S | CI-1 |  | Implemented |  | 540, (design 0116) |
| CI-3 | Tiered macOS CI: reduced macOS PR set (`clippy`, `--lib`, Seatbelt `test_feat3_os_isolation`, `sec5`, `agent-bridge`/launchers), full `workspace-test` + `gpu-wgpu` on `master`/`release/*`/`workflow_dispatch`, preserving `ci required` | P1 | S | CI-2 |  | Implemented |  | 647, (design 0120), Q116 |
| MAINT-2 | Bring the last three files under the size cap | P2 | M | MAINT-1 |  | Implemented |  | 323, 325, 331, (design 0088) |
| DOC-11 | Make the backlog show open work first | P2 | S |  |  | Implemented |  | 322, (design 0088) |
| ADOPT-1 | A study of first use, in two rounds | P1 | S |  | Yes | Planned | In | study kit ready (PR 393), (design 0059) |
| ADOPT-2 | Run summary in `submit --wait`, its JSON output and the MCP results | P2 | S |  |  | Implemented |  | 350, (design 0059) |
| ADOPT-3 | Install scripts and the scripted time to first result | P2 | M | REL-4, ADOPT-1 |  | Implemented |  | 431, (design 0059) |
| ADOPT-4 | Guides for common jobs, each with a recorded run | P2 | M | ADOPT-1, AX-1, AX-2 |  | Partial | In | 490, 491, 493, 555, 556, 558, 561, 567, 572, 574, 588, 590, (design 0059) |
| AX-1 | Matrix fan-out in `submit` and in MCP | P1 | M | ADOPT-1 |  | Implemented |  | 413, 422, 435, (design 0056), (design 0101), 0e13d69d, 58c41543, 36a2d647 |
| AX-2 | Sharded runs, with a build-once mode for Rust | P2 | M | AX-1 |  | Implemented |  | 584, 590, (design 0056), (design 0103) |
| AX-3 | Live output, `logs`, and MCP tasks; split by Q118 into AX-3a (MCP tasks and the 2026-07-28 negotiation, no wire change, may ship in `0.4.x`) and AX-3b (live output, protocol 12, `0.5.0`) | P2 | L | PROTO-4 | Q55, Q118 | Implemented |  | 440 (design 0109), 691 (AX-3a), 516 (AX-3b), (design 0056) |
| TEAM-1 | Shared plan file `.oxideswarm/plan.toml`, `plan check` and a 30-line snapshot | P2 | M | AX-1 |  | Implemented |  | 475, (design 0111) |
| TEAM-2 | Task claims and path leases as git refs, worktrees, `plan check-diff` | P2 | M | TEAM-1 | Q100 | Implemented |  | 480, (design 0111) |
| TEAM-3 | Verify gate: sync a worktree, run the task's profiles, return compact failure JSON | P2 | M | TEAM-1, AX-2 |  | Implemented |  | 482, (design 0111) |
| TEAM-4 | Circuit breaker after three identical failures, notice to the person | P2 | S | TEAM-2, TEAM-3 |  | Implemented |  | 484, (design 0111) |
| TEAM-5 | Merge flow with a verify table; this project's first wave on the plan | P2 | M | TEAM-2, TEAM-3 |  | Implemented |  | 483, 485, (design 0111) |
| TEAM-6 | Grid mailbox in the master: messages, events and files between machines, long-poll wait (protocol 11, release 0.5.0, Q101) | P2 | L | TEAM-1, PROTO-4 | Q101 | Planned | Out | (design 0111) |
| TEAM-7 | Wake-ups for idle agents (`mail watch --hook`, MCP `mail_wait`) and an `agent_bridge.py` grid backend | P2 | M | TEAM-6 |  | Planned | Out | (design 0111) |
| BUG-36 | `shard` and `submit --matrix` give the whole run one deadline equal to the task timeout | P2 | S | AX-1, AX-2 |  | Implemented |  | 486 |
| BUG-37 | `doctor` C5 GPU probe stays `Queued` when macOS `sysinfo 0.30.13` under-reports available RAM (`ram_mb: 1024` vs `submit` `0`) | P2 | S |  |  | Implemented |  | 452 |
| BUG-38 | Windows USB kit 0.4.4: `Update OxideSwarm.cmd` fails replacing locked `oxideswarm.exe` and `uninstall.ps1` drops `$InstallRoot` in prompt | P1 | S |  |  | Implemented |  | 453, 456 |
| BUG-39 | Windows: printed `icacls /remove:g` remedy exits `1332` (`ERROR_NONE_MAPPED`) when DACL contains an unresolvable SID | P2 | S |  |  | Implemented |  | 458, 461 |
| BUG-41 | `doctor` C8 fails after 60 s on a relayed worker instead of reporting the slow rate | P3 | S |  |  | Implemented |  | 474 |
| BUG-40 | A worker that has only a P2P ticket falls back to TCP `127.0.0.1:8088` when the P2P dial fails | P2 | S |  |  | Implemented |  | 464, 476 |
| BUG-42 | Unix worker control socket path exceeds `SUN_LEN` when `TMPDIR` or `OXIDESWARM_HOME` is long | P2 | S |  | agent-mac-ag | Implemented |  | 524 |
| BUG-43 | Windows worker with `--local-max-cpu-pct` boots into false `Held("host cpu above limit")` from `< 200 ms` `sysinfo` startup sample and unconsumed cached CPU | P1 | S | NET-9 |  | Implemented |  | 522 |
| BUG-44 | Locally held or idle-paused worker stays `state:connected` on master until a task refusal, causing `doctor` to stall and exit 1 | P2 | S |  | agent-mac-ag | Implemented |  | 526 |
| BUG-45 | macOS: `pre_exec` `fork()` aborts child pre-exec with `SIGKILL` when racing `libsystem_notify` `_os_alloc_once` | P1 | S | BUG-35 | agent-mac-ag | Implemented |  | 544 |
| BUG-46 | `VerifyRecord` in `.oxideswarm/verify/<task>.json` drops `base` and `skipped_profiles` needed by `oxideswarm plan pr-body --require-fresh` | P2 | S | TEAM-3, TEAM-5 |  | Implemented |  | 553 |
| BUG-47 | Windows AppContainer ACL manifest (`windows_acl_grants.txt`) concurrent write race across tasks | P1 | S | FEAT-3 |  | Implemented |  | 591 |
| BUG-48 | Windows USB installer `Get-ForeignRights` unwraps single-element array in PowerShell 5.1 | P2 | S | TOOL-1 |  | Implemented |  | 585 |
| BUG-49 | Tray app (`oxideswarm-tray`) fullscreen toggle leaves fullscreen-paused worker stranded, `--status --json` hardcodes `fullscreen_guard_enabled=false`, and Limits submenu presets lack active checkmarks | P2 | S | TRAY-1, TRAY-4 |  | Implemented |  | 592, (design 0112), Q116 |
| BUG-50 | Windows USB installer (`-Encoding ASCII`) and ACL revoke (PS 5.1 ANSI `Get-Content`) corrupt non-ASCII Windows profile paths | P2 | S | TOOL-1 |  | Implemented |  | 649, (design 0053), (design 0055), (design 0110) |
| BUG-51 | Tray app (`oxideswarm-tray`) orphans supervised Windows worker on abnormal exit (no `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object) and swallows backend thread panics | P2 | S | TRAY-1 |  | Implemented |  | 587, (design 0112) |
| BUG-52 | Windows `--isolation fs` `ensure_descendants_grant_rx` walks full directory tree on every task spawn (~8.5 s/task) | P1 | S | FEAT-3e |  | Implemented |  | 629 |
| BUG-53 | Worker `CancelTask` vs re-assigned `AssignTask` races on `sandboxes/<task_id>` after sleep/reconnect and drops same-worker re-adoption | P1 | M | FEAT-1 |  | Implemented |  | 628, (design 0121) |
| BUG-54 | Windows USB `install.ps1` skips pre-join `USERPROFILE` `sandbox_base` check under `-Isolation fs`, burning invite use and orphaning member on rollback | P1 | S | USB-1, FEAT-3 |  | Implemented |  | 663 |
| BUG-55 | `crates/cli/src/update/extract.rs` `parse_tar_size` base-256 extension uses `checked_shl(8)`, silently truncating `>= 2^64` sizes instead of returning an overflow error | P2 | S | UPD-1 |  | Implemented |  | 694 |
| BUG-56 | `scripts/agent_bridge.py send` peer freshness checks only `nodes/<peer>_state.json` (watcher heartbeat), warning falsely when `nodes/<peer>_activity.json` is fresh | P3 | S | COORD-2 |  | Implemented |  | 685 |
| BUG-57 | Windows `revoke_oxideswarm_toolchain_acls` and `windows/revoke-isolation-acls.ps1` read `windows_acl_grants.txt` without shared OS lock (`ERROR_LOCK_VIOLATION` code 33) | P1 | S | BUG-47, FEAT-3 |  | Implemented |  | 686 |
| BUG-58 | `crates/master/src/web_ui.rs::hex_decode` panics on 32-byte non-ASCII UTF-8 nonce in `GET /api/discovery/probe` (unauthenticated DoS) | P1 | S |  |  | Implemented |  | 689 |
| BUG-59 | Windows isolation `resolve_program` resolves empty/trailing-slash/dot programs outside `PATH` dir and lacks `path.rs`/`desktop.rs` error-path coverage | P2 | S | FEAT-3 |  | Planned | Out | dropped on 2026-12-22: the odd program names only reach files that the submitter can name anyway |
| BUG-60 | `KeyedRendezvousStore` `--allow-unsigned` lets unsigned lease overwrite signed keyed cluster slots | P1 | S |  |  | Implemented |  | 696 |
| BUG-61 | Pre-auth `POST /api/rendezvous/register` allows unauthenticated lease overwrite without `cluster_secret`, lacks 16 KiB body cap, and `route_required_scope` prefix match | P1 | S | BUG-60 |  | Implemented |  | 697 |
| BUG-62 | `crates/cli/src/update/extract.rs` `parse_tar_octal` accepts `'+'` sign prefix and ZIP central directory allocation is uncapped (follows `BUG-55`) | P2 | S | BUG-55 |  | Planned | Out | dropped on 2026-12-22: the archive is already signed and bounded |
| BUG-63 | Windows `acl.rs::restore_path_dacl_sddl` returns `ERROR_SUCCESS` (`os error 0`) and clobbers `GetLastError()` on DACL-less SDDL strings | P2 | S | FEAT-3 |  | Planned | Out | dropped on 2026-12-22: needs a hand-edited manifest; the effect is a wrong error code |
| BUG-64 | `crates/core/src/discovery.rs` IPv4-mapped IPv6 canonicalization, IPv6 portal fallback bracketing, and signed `'+'` port rejection | P2 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-65 | Harden Windows AppContainer `spawn.rs` environment-block, command-line, and path input validation | P1 | S | FEAT-3 |  | Implemented |  | batch of 2026-12-22 |
| BUG-66 | Quote protected-path probe variables in Windows isolation startup check (`isolation/windows/mod.rs`) | P1 | S | FEAT-3 |  | Implemented |  | 703 |
| BUG-67 | `crates/core/src/blob_transfer.rs`: `upload_blob` does not verify `BlobReply::Written::id == id` and `download_blob` does not pin first-chunk `total_size` when `expected_size` is `None` | P2 | S |  |  | Implemented |  | 702 |
| BUG-68 | Harden Windows AppContainer batch-script detection and argument quoting in `isolation/windows/spawn.rs` | P0 | S | FEAT-3 |  | Implemented |  | 701 |
| BUG-69 | Windows worker `supervise.rs`, `workloads.rs`, and `isolation.rs` perform 7 case-sensitive `PATH`/`CARGO_HOME`/`RUSTUP_HOME`/`LIB` env lookups, clobbering `effective_path` and task overrides | P1 | S | FEAT-3 |  | Implemented |  | batch of 2026-12-22 |
| BUG-70 | Windows `workspace.rs::prepare_tmp` and `checkpoint.rs::clear_dir_contents` call `remove_file` without `remove_dir` fallback on NTFS junctions (`ERROR_ACCESS_DENIED` os error 5) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 (only: `workspace.rs`) |
| BUG-71 | Harden post-build artifact path validation in worker Rust compilation runner (`crates/worker/src/runner/workloads.rs`) | P0 | S | FEAT-3 |  | Implemented |  | 698 |
| BUG-72 | Harden output artifact path containment and handle-based bounded reads in worker capture (`crates/worker/src/runner/capture.rs`) | P0 | S | FEAT-3 |  | Implemented |  | 700 |
| BUG-73 | Harden CLI symlink/reparse-point guards and bounded no-follow reads in `crates/cli/src/{matrix,pr_body,join}.rs` | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-74 | Replace recursive `OutputPattern::selects` backtracking in `crates/core/src/blob.rs` with iterative `O(pattern_len * path_len)` DP | P1 | S |  |  | Implemented |  | 707 |
| BUG-75 | Enforce per-owner and global concurrent upload slot bounds and existing-blob size verification in `crates/master/src/blob_store.rs` | P1 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-76 | Harden CLI compile and build-once source tree traversal with symlink/reparse-point guards, depth cap, and bounded regular-file reads (`crates/cli/src/cli_app/submit.rs`, `crates/cli/src/shard.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-77 | Harden CLI output artifact saving and output directory checks with pre-write path/checksum validation, atomic staged writes, and symlink/reparse-point refusal (`crates/cli/src/connect.rs`, `crates/cli/src/blobs.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 (only: path and checksum check before the first write) |
| BUG-78 | Harden contributor tray USB-kit discovery, join-token/log file opening, and `launchd` plist writes with symlink/reparse-point guards and atomic staging (`crates/tray/src/{join,supervisor,launchd}.rs`) | P1 | S | TRAY-1 |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-79 | Harden Windows worker `validate_sandbox_base_safe` (ancestor/child reparse-point checks and fail-closed `read_dir`) and `read_manifest_shared_locked` (`open_regular_file_nofollow`) in `crates/worker/src/isolation/windows/toolchain.rs` | P1 | S | FEAT-3 |  | Implemented |  | 777 |
| BUG-80 | Normalize trailing path separators and `/.` components before `symlink_metadata` via `fs_safety::symlink_metadata_no_trailing_sep` and apply to CLI root checks (`crates/core/src/fs_safety.rs`, `crates/cli/src/{usb_kit,mode_cli,plan/lease}.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-81 | Harden Windows remote-update path/reparse checks, no-follow bounded PID reads, and trailing-separator normalization in `crates/cli/src/update/apply_windows.rs` | P1 | S | UPD-1 |  | Implemented |  | 731 |
| BUG-82 | Harden Windows worker isolation path and link checks with trailing-separator and dot-component normalization (`crates/worker/src/isolation.rs`, `crates/worker/src/isolation/windows/path.rs`) | P1 | S | FEAT-3 |  | Planned | Out | dropped on 2026-12-22: only the operator's own `--isolation-read-dir` with a trailing separator passes the link check, and the resolved path is still checked |
| BUG-83 | Harden CLI join configuration and secret file writes with parent and target link/reparse-point validation (`crates/cli/src/join.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-84 | Harden CLI blobs, matrix, PR body, and shard path checks with reparse-point and trailing-separator link guards (`crates/cli/src/{blobs,matrix,pr_body,shard}.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-85 | Preserve Windows `cmd.exe` quoting, resolve System32 executables, and guard descendant process termination against PID reuse in `crates/agent_mesh/src/executor.rs` | P1 | S |  |  | Implemented |  | batch of 2026-12-22 (only: quoting and the PID check) |
| BUG-86 | Harden USB kit `SHA256SUMS` duplicate validation, passphrase line check, strict hex decoding, zeroized UTF-8 conversion, and no-follow verified archive copy (`crates/cli/src/usb_kit.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: needs rights that already allow replacing the file itself |
| BUG-87 | Harden Unix remote-update staging with trailing-separator/dot link refusal, non-blocking regular-file checks, parent normalization, and absolute system tool paths (`crates/cli/src/update/apply_unix.rs`) | P1 | S | UPD-1 |  | Planned | Out | dropped on 2026-12-22: needs rights that already allow replacing the file itself |
| BUG-88 | Harden master `members.json` persistence with symlink/reparse-point refusal, bounded no-follow reads, mode-0700 directory creation, and unique atomic temp files (`crates/master/src/members.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-89 | Harden `ClusterSecret` and `NodeKeyPair` file I/O with link/reparse/non-regular guards, bounded zeroized reads, mode-0700 directories, and unique atomic temp files (`crates/core/src/{cluster_auth,noise_auth}.rs`) | P1 | S |  |  | Implemented |  | 732 |
| BUG-90 | Harden master `TaskStore` directory setup and lock, journal, and snapshot file handling with trailing-separator link checks and non-blocking no-follow guards (`crates/master/src/store.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-91 | Harden master `BlobStore` directory and blob file I/O with link/reparse/non-regular checks, mode-0600 staging, and bounded reads (`crates/master/src/blob_store.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-92 | Fix worker `blob_cache` zero-byte eviction accounting and enforce no-follow regular-file and mode-0600 guards in `crates/worker/src/{blob_cache,blob_client}.rs` | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: the accounting error is at most one byte; the link checks cover a private cache |
| BUG-93 | Harden CLI worker limits TOML load and persist paths with symlink/reparse/non-regular guards, bounded reads, and atomic private temp files (`crates/cli/src/cli_app/worker.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-94 | Redact mistyped agent-mesh hub secrets, reject empty secrets/tokens, and bound mesh data payload reads (`crates/cli/src/agent_mesh_cmd.rs`) | P1 | S |  |  | Implemented |  | 723 |
| BUG-95 | Harden `mode_cli` dev log, tracking, and home I/O plus `count_rust_files` directory traversal with link, cycle, non-regular, and read-size guards (`crates/cli/src/mode_cli.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-96 | Harden CLI config file loading and selection with no-follow non-blocking regular-file checks, bounded reads, and symlink refusal (`crates/cli/src/config.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 (only: empty `RUSTY_GRID_CONFIG`) |
| BUG-97 | Harden worker workspace state, lock, temp, and directory measurement paths with symlink/reparse/non-regular guards, bounded reads, and unique atomic writes (`crates/worker/src/workspace.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-98 | Harden CLI P2P ticket file reading with trailing-separator normalization, symlink/reparse/non-regular refusal, and 64 KiB read cap (`crates/cli/src/{secret_cmd,members_cmd,cli_app/master}.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-99 | Harden macOS tray `launchd` plist and directory checks with trailing-separator link normalization and mode-0600 atomic writes (`crates/tray/src/launchd.rs`; overlaps `BUG-78`) | P1 | S | TRAY-1 |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-100 | Harden master port-file and P2P ticket-file writes and cleanup with symlink/reparse/non-regular refusal and unique mode-0600 atomic staging (`crates/master/src/server.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: needs a shared folder; a ticket is not a credential |
| BUG-101 | Harden CLI shard input-file reading and JUnit output path validation with no-follow non-blocking regular-file checks, handle-bounded size caps, and trailing-separator refusal (`crates/cli/src/cli_app/shard.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-102 | Harden worker Blender AutoRig staging to use the compiled-in rig script via `create_new` private writes and reject links/reparse points and non-regular files in `resolve_blender_rig_script` (`crates/worker/src/autorig/blender_provider.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 (only: compiled-in script and private staging) |
| BUG-103 | Harden Android bridge sandbox base directory validation and write-probe file creation against symlinks, reparse points, and predictable probe names (`crates/android_bridge/src/lib.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: the Android sandbox folder is private to the app |
| BUG-104 | Harden worker sandbox base directory checks, legacy cache cleanup, and leftover sandbox sweeps with trailing-separator link normalization, `create_new` probes, and `O_NONBLOCK` lock opens (`crates/worker/src/sandbox.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-105 | Harden worker stale sandbox reclaim with trailing-separator normalization, real owned non-link directory checks, and unique `--keep-sandboxes` stale rename paths (`crates/worker/src/client/tasks.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-106 | Harden agent-mesh client `--tls-ca` file reads with trailing-separator refusal, symlink/reparse/non-regular refusal, no-follow opens, and a 4 MiB handle-bounded read cap (`crates/agent_mesh/src/client.rs`) | P1 | S |  |  | Implemented |  | 721 |
| BUG-107 | Harden worker persistent identity path handling by refusing trailing separators and `.`/`..`, walking parent components with symlink/reparse checks, creating Unix `.oxideswarm` dirs with mode `0700`, and adding `O_NOFOLLOW` on exclusive creates (`crates/worker/src/identity.rs`) | P1 | S |  |  | Implemented |  | 776 |
| BUG-108 | Harden contributor tray `open_path` with concrete non-symlink directory validation/creation and switch `probe_launch_at_login` plist checks to `symlink_metadata` (`crates/tray/src/platform.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-109 | Harden CLI MapReduce file readers with shared `open_regular_file_nofollow` (`O_NONBLOCK` FIFO guard) and `is_link_or_reparse`, trailing-separator refusal, and `chunks_per_file == 0` guard (`crates/cli/src/cli_app/mapreduce.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-110 | Harden agent-mesh hub WebSocket and REST guards to reject duplicate `Origin`/`Host`/`Authorization`/`Sec-Fetch-Site` headers, enforce loopback `Origin` and `Sec-Fetch-Site` on tokenless REST endpoints, and validate strict bracketed IPv6 in `origin_is_loopback` (`crates/agent_mesh/src/hub.rs`) | P1 | S |  |  | Implemented |  | 723 |
| BUG-111 | Harden master dashboard dev-bypass and credential extraction with strict loopback authority validation and refusal of duplicate `Host`, `Sec-Fetch-Site`, `Authorization`, and `X-API-Key` headers (`crates/master/src/auth.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: a browser cannot send these requests, and a local process does not need to |
| BUG-112 | Harden master OTLP exporter for IPv6 endpoint connections, bounded HTTP status-line reads, port 0, and header CR/LF validation (`crates/master/src/otel.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-113 | Harden CLI JUnit atomic writer against trailing separators, non-regular existing targets, parent creation races, and symlink opens (`crates/cli/src/shard/junit.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 (only: creation race and non-regular target) |
| BUG-114 | Harden CLI updater HTTP policy, duplicate/ambiguous response headers, and chunked framing validation (`crates/cli/src/update/release.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: stricter HTTP rules for a server that already controls the TLS connection |
| BUG-115 | Harden CLI plan file reader against trailing separators and symlink/reparse parent directories (`crates/cli/src/plan.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-116 | Harden CLI Unix binary swap with non-blocking regular-file opens, trailing separator checks, and non-regular backup guards (`crates/cli/src/update/apply_unix.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: needs rights that already allow replacing the file itself |
| BUG-117 | Harden agent-mesh remote backend secret-requirement host parsing, connected non-loopback peer verification, and auto-discovery port validation (`crates/agent_mesh/src/remote_backend.rs`) | P1 | S |  |  | Implemented |  | 721 |
| BUG-118 | Harden master cold result storage against FIFO open blocking, post-prepare shard/root link replacement, and non-regular target paths (`crates/master/src/cold_results.rs`) | P1 | S |  |  | Implemented |  | 726 |
| BUG-119 | Harden master durable task store file handling against symlinks, reparse points, FIFO open blocking, and unbounded snapshot reads (`crates/master/src/store.rs`) | P1 | S |  |  | Implemented |  | 729 |
| BUG-120 | Harden master P2P key file handling against symlinks, reparse points, FIFO open blocking, oversized reads, and symlinked parents (`crates/master/src/server.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-121 | Harden agent-mesh inbox delivery against symlinked existing ancestors and pre-existing non-regular target paths (`crates/agent_mesh/src/delivery.rs`) | P1 | S |  |  | Implemented |  | 721 |
| BUG-122 | Harden `scripts/agent_bridge.py` relay safety to mark unverified senders on `inbox`/`peek`/`watch` and refuse `owner`/`agent-owner` sends (`scripts/agent_bridge.py`) | P1 | S |  |  | Implemented |  | 717 |
| BUG-123 | Harden Windows `revoke-isolation-acls.ps1` crash cleanup for manifest emptying, protected-descendant ACE revocation, AppContainer profile deletion retries/errors, and `%TMP%`/`%TEMP%` lock handling (`windows/revoke-isolation-acls.ps1`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-124 | Harden Windows AppContainer probe manifest recording, startup profile sweep retries, and exclusive non-interactive private Desktop guards (`crates/worker/src/isolation/windows/{mod,desktop}.rs`) | P1 | S |  |  | Implemented |  | 776 |
| BUG-125 | Harden Windows `ProcessTree` fallback teardown (`kill_async(None)` PID-reuse guard, awaited `taskkill`/AppContainer ordering, `CREATE_NO_WINDOW`) (`crates/worker/src/process_tree.rs`) | P1 | S |  |  | Implemented |  | 776 |
| BUG-126 | Harden worker staging sandbox root symlink/reparse-point (including trailing-separator) validation and reserved `.oxideswarm_checkpoint` input guards (`crates/worker/src/staging.rs`) | P1 | S |  |  | Implemented |  | 776 |
| BUG-127 | Harden MCP `shard` `junit_out` and confined-directory guards against trailing separators and rooted/drive-relative paths (`crates/cli/src/mcp/shard.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: rooted paths are already refused |
| BUG-128 | Harden worker daily task budget persistence against trailing-separator paths, symlink/reparse-point ancestors, non-regular targets, and oversized reads (`crates/worker/src/limits.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: link and file-type checks on the user's own files; they stop no attacker and break normal links |
| BUG-129 | Harden Windows self-update `oxctl.ps1` ancestor directory validation, tracked PID handle reads, staged parent/trailing-separator checks, and no-window launch (`crates/cli/src/update/apply_windows.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: `BUG-81` has the checks that matter; the rest covers the updater's own private folder |
| BUG-130 | Harden update archive extraction (`dest_dir`/archive link and FIFO checks, `RemoveOnDrop` cleanup on failure, 4 MiB ZIP central-directory cap, smoke-check orphan guard) (`crates/cli/src/update/extract.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: the archive is already signed and extracted into a fresh private folder |
| BUG-131 | Migrate remaining Windows isolation DACL mutators onto verified no-follow handles and harden trailing-separator reparse detection and `vswhere` spawning (`crates/worker/src/isolation/windows/path.rs`) | P1 | S |  |  | Implemented |  | 776 |
| BUG-132 | Harden CLI/MCP `verify_gate` `repo_dir` link validation, non-regular verify record checks, and no-follow/non-blocking rate-limit ledger I/O (`crates/cli/src/verify_gate.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 (only: creation race) |
| BUG-133 | Harden CLI self-update pinned `--version` tag matching, duplicate release asset rejection, and private staging directory creation (`crates/cli/src/update/mod.rs`) | P1 | S |  |  | Implemented |  | 730 |
| BUG-134 | Harden `scripts/study_timer.py` PII guards, interactive error recovery, no-follow/bounded JSON I/O, and Markdown summary escaping (`scripts/study_timer.py`, `tests/test_study_timer.py`) | P1 | S |  |  | Implemented |  | 777 |
| BUG-135 | Harden `size_check` root/allowlist ancestor links and no-follow/FIFO file reads (`crates/cli/src/size_check.rs`) | P1 | S |  |  | Implemented |  | 722 |
| BUG-136 | Harden `scripts/release_skew.py` FD cleanup, env/monotonic deadlines, bounded no-follow I/O, and Markdown cell escaping (`scripts/release_skew.py`, `tests/test_release_skew.py`) | P1 | S |  |  | Implemented |  | 719 |
| BUG-137 | Fix `scripts/ci_push_runs.py` GitHub Actions timestamped `test ... FAILED` log matching, date-window validation, URL encoding, and bounded `gh` error handling (`scripts/ci_push_runs.py`, `tests/test_ci_push_runs.py`) | P1 | S |  |  | Implemented |  | 720 |
| BUG-138 | Harden `oxideswarm doctor` throughput probe temp-file cleanup on cancellation, upload timeout bounding, and `temp_dir` link/reparse validation (`crates/cli/src/doctor.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: the upload limit could fail a slow link that passes today |
| BUG-139 | Harden `submit --verify` / MCP verify target selection (`feat:workspaces`, nonzero replicas) and shared send/recv/connect deadlines (`crates/cli/src/cli_app/submit.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-140 | Harden `scripts/ci_heartbeat.py` interval/log-path guards and thread/child teardown with unit tests (`scripts/ci_heartbeat.py`, `tests/test_ci_heartbeat.py`) | P1 | S |  |  | Implemented |  | 754 |
| BUG-141 | Harden `benchmarks/endurance/remote_soak.py` no-follow/non-blocking/bounded secret and port-file I/O and worker spawn FD cleanup (`benchmarks/endurance/remote_soak.py`, `tests/test_endurance_harness.py`) | P1 | S |  |  | Implemented |  | 756 |
| BUG-142 | Harden MCP `doctor` numeric parameter bounds (`expect_workers`, `timeout_secs`, `gpu_dim`, `spread_tasks`) and target discovery error propagation (`crates/cli/src/mcp/doctor.rs`) | P1 | S |  |  | Implemented |  | 761 |
| BUG-143 | Harden `scripts/ci_changes.py` control-character path filtering, fail-closed `git` timeout/error handling, and no-follow `GITHUB_OUTPUT` writes (`scripts/ci_changes.py`, `tests/test_ci_changes.py`) | P1 | S |  |  | Implemented |  | 754 |
| BUG-144 | Harden MCP `workers` argument validation, OS/arch alias normalization, and `can_execute_gpu` matching (`crates/cli/src/mcp/workers.rs`) | P1 | S |  |  | Implemented |  | 761 |
| BUG-145 | Harden `benchmarks/grid/bench_grid.py` FD cleanup, env/monotonic deadlines, and atomic no-follow result JSON writes (`benchmarks/grid/bench_grid.py`, `benchmarks/grid/test_bench_grid.py`) | P1 | S |  |  | Implemented |  | 764 |
| BUG-146 | Enforce defense-in-depth argument type and bounds validation inside MCP `verify` handler (`crates/cli/src/mcp/verify.rs`) | P1 | S |  |  | Implemented |  | 761 |
| BUG-147 | Bound MCP `matrix` blob upload/download connections by shared wait deadline and cancellation (`crates/cli/src/mcp/submit_matrix.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-148 | Harden `benchmarks/sweep/bench_sweep.py` FD cleanup, monotonic deadlines, and atomic no-follow result JSON writes (`benchmarks/sweep/bench_sweep.py`, `benchmarks/sweep/test_bench_sweep.py`) | P1 | S |  |  | Implemented |  | 764 |
| BUG-149 | Harden `benchmarks/grid/bench_shard_r2_m1.py` log/sysfs FD closure, `TMP*` env isolation, monotonic deadlines, bounded log tail, and atomic no-follow result writes (`benchmarks/grid/bench_shard_r2_m1.py`, `benchmarks/grid/test_bench_shard.py`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 (only: log handles, clock and bounded tail) |
| BUG-150 | Bound MCP `tasks/result` and `tasks/list` RPCs by deadline/cancellation and fail closed on `tasks/cancel` follow-up errors (`crates/cli/src/mcp/tasks.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-151 | Harden `benchmarks/grid/bench_m15_quickstart.py` archive HTTP no-follow/regular-file guard, bounded seek `_tail_text`, immediate log FD close, and atomic result writes (`benchmarks/grid/bench_m15_quickstart.py`, `benchmarks/grid/test_bench_m15.py`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 (only: bounded tail) |
| BUG-152 | Harden `benchmarks/grid/scale_harness.py` CLI bounds validation, `sysctl`/`run_once` timeouts, `OXIDESWARM_HOME` isolation, and atomic result JSON writes (`benchmarks/grid/scale_harness.py`, `tests/test_scale_harness.py`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: the environment is already isolated; the new timeout would lose finished runs |
| BUG-153 | Harden MCP `plan_snapshot` direct validation, base ref guard, and `confine_mcp_path` link validation (`crates/cli/src/mcp/plan.rs`) | P1 | S |  |  | Implemented |  | 761 |
| BUG-154 | Harden `benchmarks/campaigns/driver.py` NTFS junction secret-input guard, `atomic_write_json`/resume no-follow guards, and finite CLI bounds (`benchmarks/campaigns/driver.py`, `tests/test_campaign_driver.py`) | P1 | S |  |  | Implemented |  | 767 |
| BUG-155 | Harden `scripts/agent_node.py` finite/non-bool `timeout_ms` and chunk metadata guards, monotonic duration, `ps`/`taskkill` timeouts, and atomic no-follow asset writes (`scripts/agent_node.py`, `tests/test_agent_mesh_python_node_chunks.py`) | P1 | S |  |  | Implemented |  | 777 |
| BUG-156 | Cap `StampedStream::poll_write_vectored` chunks for Windows `AFD.sys`, clamp zero heartbeat/poller intervals with `Delay`, and saturate tracker arithmetic (`crates/worker/src/heartbeat.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-157 | Harden `scripts/sync_network/sync_network.py` UDP socket closure, atomic/bounded no-follow I/O, monotonic server timeout + socket deadline, and CLI bounds validation (`scripts/sync_network/sync_network.py`, `tests/test_sync_network.py`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 (only: server timeout, clock and bounded read) |
| BUG-158 | Harden `benchmarks/endurance/endurance.py` immediate parent log FD closure, bounded log/ticket reads, and atomic no-follow record/port/sample writes (`benchmarks/endurance/endurance.py`, `tests/test_endurance_io_guards.py`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 (only: log handles and bounded ticket read) |
| BUG-159 | Enforce `MAX_TX_QUEUE_BYTES` on single large writes, wake TX waiter on RX `DropConn`, and guard delay overflow in worker network simulator (`crates/worker/src/sim.rs`) | P1 | S |  |  | Implemented |  | 777 |
| BUG-160 | Harden `benchmarks/model-bringup/laya_session1.py` atomic no-follow JSON writes, `dir_bytes` `S_ISREG` guard, `load_sentences` dict/regular/16 MiB guard, and `--phase-timeout` (`benchmarks/model-bringup/laya_session1.py`, `tests/test_laya_session1.py`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: each record has a new name |
| BUG-161 | Retry failed OS keep-awake releases, epoch-guard stale power-source probes against `Q115` battery races, and reconcile stuck assertions on idle refresh (`crates/worker/src/power/keep_awake.rs`) | P1 | S |  |  | Implemented |  | 776 |
| BUG-162 | Add upfront MCP `shard` argument validation, bounded/cancellable blob I/O deadlines, and NUL/trailing-separator `junit_out` path guards (`crates/cli/src/mcp/shard.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-163 | Harden runner `supervise.rs` case-insensitive `.JSON` custom target spec block, Windows `Path`/`Lib` env casing handling, and fail-closed `resolve_workspace_cwd` canonical check (`crates/worker/src/runner/supervise.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: the environment part landed as `BUG-69`; the target and working-directory checks add nothing to the existing ones |
| BUG-164 | Add upfront MCP `task_result` argument validation, cancellable dedicated connect/resolve, and last-known status preservation on poll timeout (`crates/cli/src/mcp/task_result.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-165 | Enforce checkpoint Windows depth/node caps, cross-platform unpack depth guard, and NTFS junction clearing (`crates/worker/src/checkpoint.rs`) | P1 | S |  |  | Implemented |  | 777 |
| BUG-166 | Harden master rendezvous `cluster_secret` read-auth bypass guard, `409 Conflict` stale-lease replay protection, and `sanitize_http_origin` `web_ui_url` check (`crates/master/src/rendezvous.rs`, `crates/master/src/web_ui.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-167 | Enforce strict JSON argument type validation across `AgentGridBridge` `grid_*` command handlers (`crates/agent_mesh/src/bridge.rs`) | P1 | S |  |  | Implemented |  | batch of 2026-12-22 |
| BUG-168 | Enforce strict `shell_exec` `cmd`/`env`/`cwd` validation and typed `sha256_verify` checks in `CommandExecutor` (`crates/agent_mesh/src/executor.rs`) | P1 | S |  |  | Implemented |  | 727 |
| BUG-169 | Harden `TaskSpec::validate` and `Task::validate` for `RustCompilation` paths/`crate_name`, NUL/env guards, and duplicate `staged_files` rejection (`crates/core/src/task.rs`) | P1 | S |  |  | Planned | Out | dropped on 2026-12-22: the worker already refuses traversal; the check refuses valid names |
| BUG-170 | Add next-step remediation hints to Windows AppContainer isolation startup notices and `CreateAppContainerProfile` errors (`crates/worker/src/isolation/windows/`) | P2 | S |  |  | Implemented |  | 776 |
| BUG-171 | Add `oxideswarm workers` next-step hint to `GridError::NoEligibleWorker` error output (`crates/core/src/error.rs`) | P2 | S |  |  | Implemented |  | 762 |
| LV-4 | An inventory of `unsafe`, with comments, a lint and Miri | P2 | M |  |  | Implemented |  | 324, 330, 336, 337, 340, (design 0058) |
| LV-15 | Release runbook, secret inventory and a second releaser | P2 | M | LV-5 | Yes | Partial | In | 351, 532, 557, (design 0058) |
| LV-18 | Fuzz targets for the remaining parsers of untrusted bytes | P1 | M | LV-1 |  | Implemented |  | 326, 335, 693 (MA4 6 network targets), plain branch `mac/fuzz-tier2` (MA25 11 targets), (design 0058) |
| LAUNCH-1 | Hold the public launch for the stability release and its records | P1 | S | TEST-24, TEST-25, LINK-1, ADOPT-1 | Yes | Planned | Out |  |
| LAUNCH-2 | Install and run from the README alone on clean machines | P1 | S | LAUNCH-1 |  | Planned | Out |  |
| LAUNCH-3 | Record the demo of the user story | P1 | M | LAUNCH-2 | Yes | Planned | Out |  |
| LAUNCH-4 | Put the demo, the release and the benchmarks at the top of the README | P1 | S | LAUNCH-3, BENCH-7 |  | Planned | Out |  |
| LAUNCH-5 | Announce the release | P2 | S | LAUNCH-4 | Yes | Planned | Out |  |
| COORD-1 | Claim design numbers, Q ids, phases and item ids on the hub | P2 | S |  |  | Implemented |  | 295, (design 0087) |
| COORD-2 | Changed files on the activity record, with an overlap check | P2 | S |  |  | Implemented |  | 295, (design 0087) |
| COORD-3 | One shared place for process lessons | P2 | S |  |  | Implemented |  | 294, (design 0087) |
| APP-4 | Trial: Anima Engine trials on the owner's two machines, checksums compared, a sweep through the grid | P1 | S |  | Yes | Partial | Out | (design 0063), (design 0089) |
| VERIFY-1 | Run a task again on other workers and compare its outputs (`submit --verify`) | P1 | M |  |  | Implemented |  | 296, (design 0089) |
| VERIFY-2 | Replicas of `submit --verify` on the same operating system and architecture by default (`--verify-any-system` for any) | P1 | S | VERIFY-1 |  | Implemented |  | 312, (design 0089) |
| APP-5 | Guide: Anima Engine sweeps on OxideSwarm, with a recorded run | P2 | S | APP-4, VERIFY-1 |  | Planned | Out | (design 0089) |
| BENCH-2 | The method and the sweep harness for benchmark records | P1 | M |  |  | Implemented |  | 314, (design 0093) |
| BENCH-3 | Sweep scaling: the fastest machine alone, each machine through the grid, both | P1 | M | BENCH-2 | Q90 | Partial | Out | 349, (design 0093) |
| BENCH-4 | Offload against local work, with the laptop's own CPU time | P2 | S | BENCH-2 | Q92 | Planned | Out | (design 0093) |
| BENCH-5 | Per-task overhead and the break-even task length on a LAN | P2 | S | BENCH-2 |  | Planned | Out | (design 0093) |
| BENCH-6 | Two networks: link kind, latency, transfer rate and a sweep | P1 | S | BENCH-3, BENCH-5 | Yes | Planned | Out | (design 0093) |
| BENCH-7 | Benchmark headlines at the top of the README; the interconnect report by Q91 | P1 | S | BENCH-3, BENCH-4, BENCH-5, BENCH-6 | Q91 | Planned | Out | (design 0093) |
| BENCH-8 | Find why the two-machine W1 sweep reached 73 % efficiency, not 85 % | P2 | S | BENCH-3 |  | Implemented |  | 355, (design 0093) |
| BENCH-9 | Split the per-machine cost of running W1 through the grid into task process time and slot idle time | P2 | S | BENCH-8 | Q93 | Partial | Out | 354, (design 0093) |
| R21 | Spike: what Mesh-LLM already does of the planned model items | P1 | S |  | Yes | Partial | Out | 546, 550, (design 0064) |
| APP-1 | Trial: a coding agent on a Mac (LIVA later, Q98), the model on another machine, over an SSH forward | P1 | S |  | Yes | Partial | Out | 562, 590, (design 0061) |
| R22 | Spike: the concurrency knee of a model server, reached from another machine | P1 | S | APP-1 |  | Partial | Out | 254, 562, (design 0067) |
| R14 | Spike: where the time goes from an empty machine to the first token | P2 | S |  | Yes | Planned | Out | (design 0056) |
| R15 | Spike: the cost of pushing weights through llama.cpp's RPC backend | P2 | S |  | Yes | Planned | Out | (design 0062) |
| R16 | Spike: whether `ggml-rpc-server` survives a connection through a relay | P2 | S |  | Yes | Planned | Out | (design 0062) |
| R17 | Spike: a quantised model built from memory with `llama_model_init_from_user` | P2 | S |  | Yes | Planned | Out | (design 0062) |
| R18 | Spike: the cost of a boundary in a split whose head has a GPU | P3 | S |  | Yes | Planned | Out | (design 0062) |
| FEAT-9b | Report usable GPU memory live, not the configured total | P2 | M | FEAT-9 |  | Partial | Out | 512, 514, (design 0067) |
| LLM-1 | Expert routing through local model servers: a guide and a script | P2 | S | R21 |  | Planned | Out | (design 0038) |
| LLM-15 | Spike: Laya as a fast router in front of the model services, then a decision | P3 | S | R21 |  | Planned | Out | 368 |
| LLM-9 | Named model services (`worker --serve`) and a client tunnel (`llm connect`) | P1 | L | APP-1 | Q42 | Planned | Out | (design 0061) |
| LLM-14 | Knee-point admission and interactive versus batch bands for model requests | P2 | M | R22, LLM-9 |  | Planned | Out | 576, (design 0067) |
| LLM-6 | OpenAI-compatible gateway (`llm serve`) | P2 | M | LLM-1, LLM-9 |  | Planned | Out | (design 0056) |
| LLM-3 | Memory-aware placement for model services | P2 | M | FEAT-9b |  | Planned | Out | (design 0038) |
| LLM-12 | The runner: a model server that takes its model from a stream | P2 | L | R15, R17, LLM-9 | Q45, Q46 | Planned | Out | (design 0062) |
| LLM-13 | `llm push`: weights by tensor through the tunnel, with a cache on the target | P2 | M | LLM-9, LLM-12 | Q45 | Planned | Out | (design 0062) |
| LLM-2 | Service tasks | P2 | L | FEAT-1, FEAT-8, R21 |  | Planned | Out | (design 0038) |
| LLM-4 | Authenticated tunnel for llama.cpp RPC traffic | P3 | L | LLM-2, LLM-9, R16 |  | Planned | Out | (design 0038) |
| LLM-5 | `llm up` and `llm down` for a split model, with the head on a worker | P3 | M | LLM-3, LLM-4, R18 | Q45, Q47 | Planned | Out | (design 0038) |
| LLM-7 | Model distribution and model choice by probe (`llm pull`) | P3 | M | SCALE-3, R14 |  | Planned | Out | (design 0056) |
| LLM-8 | Batch inference (`llm batch`) | P3 | M | LLM-1 |  | Planned | Out | (design 0056) |
| LLM-10 | Usage records for tunnels (`llm usage`) | P3 | M | LLM-9, ENROLL-1 |  | Planned | Out | (design 0061) |
| LLM-11 | A balance per member, display only | P3 | S | LLM-10 | Q14 | Planned | Out | (design 0061) |
| HOST-1 | Spike: OS overhead of model decode on our machines (Windows desktop, headless Linux, tuned headless Linux) | P2 | S |  | Yes | Planned | Out | (design 0114) |
| HOST-4 | Guide: a fast model worker | P3 | S | HOST-1 |  | Planned | Out | (design 0114) |
| HOST-2 | Host factors (huge pages, physical cores, a desktop on the GPU) in the worker log and `doctor` | P3 | S | HOST-1 | Q106 | Planned | Out | (design 0114) |
| HOST-3 | Process profile for model services on an opted-in worker: priority, pinned cores, huge pages | P2 | M | HOST-1, LLM-9 | Q106 | Planned | Out | (design 0114) |
| HOST-5 | Headless Linux worker image booted from the USB kit | P2 | L | HOST-1, HOST-3 | Q106, Q107 | Planned | Out | (design 0114) |
| ECO-9 | Per-participant quotas: running tasks, slots and priority | P2 | L | ENROLL-1 | Q97 (decided 2026-11-19) | Planned | Out | (design 0094) |
| NET-9 | Contributor controls on each machine: CPU, hours, battery, metered network, a local stop | P2 | M |  | Q97 (decided 2026-11-19) | Implemented |  | 472, 478, 481, 523, (design 0094), (design 0113) |
| TRAY-1 | Tray app: start and watch the worker, state, Pause/Resume, Limits, logs, Quit | P2 | M | NET-9 | Q102 | Partial | Out | 469, 494, 535, (design 0112), Q116 |
| TRAY-2 | Tray app: first-run join from a token, invite or USB kit; verified updates | P2 | M | TRAY-1 |  | Partial | Out | 469, 594, (design 0112), Q116 |
| TRAY-3 | Tray app in the USB kit and installers, start at logon by default, `--no-tray` | P2 | S | TRAY-1 |  | Partial | Out | 469, 535, (design 0112), Q116 |
| TRAY-4 | Pause while a full-screen program runs; GPU on/off for new tasks | P2 | M | TRAY-1, NET-9 |  | Partial | Out | 469, 494, 535, (design 0112), Q116 |
| NET-10 | Contribution credits per participant, display only | P2 | M | ECO-9 | Q96, Q97 (decided 2026-11-19) | Planned | Out | (design 0094) |
| APP-6 | Pilot campaign: an Anima Engine sweep on several owners' machines, every result verified | P2 | M | ENROLL-1, APP-4, NET-9, NET-10 | Q94, Q95 (decided 2026-11-19) | Planned | Out | 376, 383, (design 0094) |
| UPD-1 | Verified remote update (`oxideswarm update` check, ed25519 + SHA-256 verification, atomic swap, `--rollback`, USB kit online-first fallback) | P1 | L |  | Q109, Q110, Q111 | Partial | Out | 622, 623, 624, 651 (merged in 0.4.10 #716, Q111 offline signing; live R5 verification pending v0.4.10 publish), (design 0118), Q116 |
| PWR-1 | Cross-platform sleep simulation harness (`SIGSTOP`/`SIGCONT` + Windows suspend + black-hole TCP proxy) and mid-task E2E tests | P1 | M |  |  | Implemented |  | 635, (design 0121) |
| PWR-2 | Worker wake detection (`SystemTime` vs `Instant` jump > 2x heartbeat interval -> immediate reconnect, grace adjustment, `Register` log) | P1 | S |  |  | Implemented |  | 636, (design 0121) |
| PWR-3 | OS pre-sleep notice (Windows/macOS/Linux suspend signal -> drain/checkpoint + `Disconnecting { reason: "system sleep" }` + resume reconnect, no wire change) | P1 | M |  |  | Implemented |  | 637, 644, (design 0121), Q116 |
| PWR-4 | Keep awake while working (prevent idle sleep only while `active_tasks > 0` on mains power; off on battery; tray toggle default on) | P2 | S | PWR-3, TRAY-1 | Q115 (decided 2026-12-07) | Implemented |  | 645, 650, (design 0121), Q116 |

## Phase 0: integrate open work

Do this phase first. Later items assume its result.

## Phase 1: stop the harm

These items remove ways to lose data or to run code without authorisation.

## Phase 2: make the tests trustworthy

The full suite must pass on a clean machine before CI can require it.

### TEST-24: Test large transfers between machines

- **Evidence:** Read, on 2026-11-14 at `master` `f486885`. The largest file in the end-to-end
  blob tests is 5 MiB plus 123 bytes (`tests/blob_transfer_e2e.rs:183`). The largest tree is
  10,000 small files (`tests/blob_upload_pipelining_e2e.rs`). The defaults allow far more: the
  master's blob store holds 4 GiB (`DEFAULT_BLOB_STORE_MAX_BYTES`), the worker cache 2 GiB
  (`DEFAULT_BLOB_CACHE_MAX_BYTES`) and a task's outputs 1 GiB (`DEFAULT_OUTPUT_LIMIT_BYTES`).
  From the code, a dropped upload starts again at offset 0 (`blob_store.rs`: `write_chunk`), and
  one blob moves at most 4 MiB per round trip (`blob_transfer.rs`: `upload_blob`,
  `download_blob`).
- **Problem:** Nobody knows whether memory stays flat as a file grows, how long a large input
  takes over LAN or a relay, or whether a slow TCP link can delay a heartbeat past the 10 s
  timeout during a transfer. Design 0062 plans to move model weights of several GB.
- **Do:** Follow D1 and D2 of [design 0065](design/0065-large-transfer-and-long-run-tests.md).
  1. Add `benchmarks/endurance/endurance.py` with the subcommands `transfer`, `throttle` and
     `sample`, standard library only, under the rules of `benchmarks/grid/bench_grid.py`: own
     processes, private homes, stop by handle, no host names in records.
  2. Run scenarios T1 to T9 on loopback, then on two machines over LAN TCP, LAN QUIC and a relay.
     Use a master started for the run with a temporary home and its own ports, never the trial
     cluster or `~/.oxideswarm`.
  3. Add `tests/test_endurance_harness.py` (helpers without a binary) and run it in the CI job
     `agent-bridge`.
  4. For every failed check, open an item or write a failing regression test (rule 4).
- **Done when:** The records of T1 to T9 for loopback and for two machines are committed under
  `benchmarks/endurance/results/`, and every failed check has its own item or regression test.
- **Partial (2026-11-19, pull request 374):** Added `benchmarks/endurance/endurance.py` (`transfer`, `throttle`,
  `sample`, Python 3 standard library only), `benchmarks/endurance/README.md`, and
  `tests/test_endurance_harness.py` (`14/14` passed, wired into CI `agent-bridge`), and ran
  loopback scenarios on Windows `x86_64` (`rusty-grid 0.4.3` at `a3e5b71`, Windows Defender
  real-time protection on): `7/7` passed in `2,648.17 s`
  (`benchmarks/endurance/results/2026-11-19-loopback-windows-amd64-intel-core-i5-14600kf.json`):
  `T1` (`1 GiB` `10.033 s`, `3 GiB` `67.899 s`; peak RSS delta `-3.9 MiB` master / `-2.8 MiB`
  worker / `+0.64 MiB` client vs `128 MiB` bound), `T2` (`20,000` files, `173,998,510 B`,
  `233.124 s`, `20,001` blobs stored), `T3` (`1,000 MiB` output `10.757 s` ok; `1,100 MiB`
  refused naming `--output-limit-mb`), `T4` (second `3 GiB` submit uploaded `0` blobs / `0 B`),
  `T6` (`64 MiB` fetch cut via loopback proxy recovered cleanly in `4.440 s`, `0` `.part`
  leftovers), `T7` (`256 MiB` in + `256 MiB` out over `2.0 Mbit/s` / `50 ms` RTT TCP finished in
  `2,164.622 s` with `worker_reaped = false`), and `T8` (`--blob-store-mb 64` refused `72 MiB`
  and concurrent `40 + 40 MiB` uploads naming `--blob-store-mb`, `0` tmp leftovers). `T1 (8 GiB)`,
  `T2 (100,000 files)`, `T5`, `T9`, and two-machine `lan-tcp` / `lan-quic` / `quic-relay` links
  remain for step 2.
- **Progress (2026-11-24, step 2 loopback missing + two-machine `lan-tcp` at `cb25d6f4`):** Added two-machine
  remote master support (`--master`, `--secret-file`, `--target-worker`, `--master-pid`,
  `--master-blob-dir`, `--master-log`, `throttle`, `@ticket_file`) and `state:busy` eligibility fix
  in `benchmarks/endurance/endurance.py` (`tests/test_endurance_harness.py` `22/22`), and recorded:
  1. **macOS `aarch64` loopback missing scenarios (`benchmarks/endurance/results/2026-11-23-loopback-macos-arm64-apple-m5.json`, Apple M5, `rusty-grid 0.4.4`):** `4/4` PASS:
     `T1` (`1 GiB` `4.743 s`, `3 GiB` `15.683 s`, `8 GiB` `43.513 s`), `T2` (`100,000` files, `869,791,259 B`,
     `100,001` blobs, `598.149 s`), `T5` (`64 MiB` TCP proxy cut at `33,587,867 B`, resubmit `64 MiB` in `0.351 s`),
     and `T9` (`3 GiB` x `3` sequential tasks verified).
  2. **Two-machine `lan-tcp` (`benchmarks/endurance/results/2026-11-24-lan-tcp-macos-arm64-to-windows-amd64.json`, Mac master -> Windows case PC `--isolation off`, Windows Defender real-time protection on, measured ping RTT `9.028 ms`, `rusty-grid 0.4.4`):** `9/9` PASS (`T1`–`T9`):
     `T1` (`1 GiB` `19.714 s` / `51.943 MiB/s`, `3 GiB` `60.255 s` / `50.983 MiB/s`, `8 GiB` `201.483 s` /
     `40.659 MiB/s`; master peak RSS delta `+0.20 MiB`, client `-0.34 MiB` vs `128 MiB` bound),
     `T2` (`100,000` files, `869,019,579 B`, `581.938 s`, `100,001` blobs, master peak RSS `92.0 MiB`),
     `T3` (`1,000 MiB` `19.663 s` ok; `1,100 MiB` refused naming `--output-limit-mb` in `3.072 s`),
     `T4` (second `3 GiB` submit uploaded `0` blobs / `0 B` in `52.104 s`),
     `T5` (`64 MiB` TCP proxy cut at `33,555,566 B`, resubmit uploaded `67,108,864 B` in `1.312 s`),
     `T6` (`64 MiB` via Windows `12 Mbit/s` `ThrottleProxy` cut at `236,193 B` on `.part` creation, requeued &
     completed in `5.353 s`, `2` master failover/disconnect log hits, `0` `.part` leftovers in `cache/blobs/tmp`),
     `T7` (`256 MiB` in + `256 MiB` out via Windows `2.0 Mbit/s` / `50 ms` RTT `ThrottleProxy` finished in
     `2,160.519 s` with `worker_reaped = false`, `0` reap log hits, output BLAKE3 `ae3cf061...` verified),
     `T8` (secondary `:18189` master `--blob-store-mb 64` + `win-t8-lab` refused `72 MiB` in `0.046 s` and second
     concurrent `40 MiB` upload naming `--blob-store-mb` while completing the first, `0` tmp leftovers), and
     `T9` (`3 GiB` x `3` sequential tasks `61.953 s` / `52.873 s` / `53.029 s`, all verified).
  Remains `Partial | In` pending `lan-quic` and `quic-relay` two-machine runs and `Q58` answer (per `AGENT_RULES.md`
  Rule 2, active P2P tickets are never placed on Google Drive and await owner ticket carry; `quic-relay` also
  needs separate-network routing because `iroh` on the same LAN upgrades direct QUIC connections and exposes
  no CLI relay-only switch).

### TEST-25: Run a cluster for 24 hours under load and faults

- **Evidence:** Read, on 2026-11-14 at `master` `f486885`. Every CI job has a timeout of at most
  90 minutes (`.github/workflows/ci.yml`). The longest script outside CI, `bench_grid.py`, takes
  about 10 minutes. No committed record measures the memory, handles or disk of a cluster over
  hours.
- **Problem:** A slow leak of memory, handles or disk, or a task lost after many restarts, shows up
  only after hours. The USB kit runs workers for days on other people's machines.
- **Do:** Follow D3 of [design 0065](design/0065-large-transfer-and-long-run-tests.md).
  1. Add the subcommand `soak` to `benchmarks/endurance/endurance.py`, with a seeded load, the
     faults of D3 (worker kill, master restart on its state directory, link cuts, bursts to the
     queue cap) and a ledger of every task submitted.
  2. Run it for 24 hours on a Mac master and two Windows workers, with temporary homes and their
     own ports (Q57).
- **Done when:** The 24-hour record is committed. It passes the checks of D3, or every failed
  check has its own item or regression test.
- **Partial (2026-11-19, step 1, pull request 381):** Added `soak` subcommand
  of D3 to `benchmarks/endurance/endurance.py` (`--duration`, `--fault-scale`, `--load-scale`,
  `--sample-interval`, `--workers`, `--slots`, `--workspaces`, `--max-queue-size`, `--state-dir`
  master restart, worker kill/restart, `ThrottleProxy` link cuts, queue-cap burst, `TaskLedger`
  + master `/api/tasks` + log evidence audit, D3 item 6 checks + fault-completeness check), unit
  tests in `tests/test_endurance_harness.py` (`20/20` passed), and one 45-minute Windows `x86_64`
  loopback record on `rusty-grid 0.4.4` at `4c11a45`
  (`benchmarks/endurance/results/2026-11-19-soak-45m-loopback-windows-amd64-intel-core-i5-14600kf.json`):
  all `6/6` checks passed in `2,704.22 s` across `2,185` submitted and unique master-logged tasks
  (`1,350` `noop`, `225` `new_input`, `225` `reused_input`, `90` `output`, `45` `workspace_sync`,
  `45` `cancel`, `45` `probe`, `160` `queue_burst`; `2,140` `ok`, `45` `cancelled`, `0`
  lost/duplicate/hash mismatch/submit failure/queue errors; `4` retries/orphan requeues reported by
  `/api/tasks` and master `INFO` logs; debug-only stale/late counts unmeasured at `INFO`), `16/16`
  injected faults (`8` worker kills, `5` link cuts, `2` queue bursts, `1` master restart), per-process
  master RSS `16.0 -> 35.5 MiB` (gen 0) and `29.2 -> 40.3 MiB` (gen 1) and worker RSS
  `15.2–31.7 MiB`, `journal.bin` shrinking `1,525,821 -> 24 B` and `801,453 -> 24 B`, idle stores
  and mid-run worker cache (`<= 2,125.0 MiB` peak during pinned work, `<= 2,030.0 MiB` idle) within
  bounds, fault-excluded clean probe p99 `130.85 -> 146.51 ms` (`14`/`16` samples, ratio `1.1197`),
  and `0` leftover PIDs or task process trees. The 24-hour 3-machine run (Mac master + two Windows
  workers, Q57) remains for step 2.
- **Partial (2026-11-19, remote-worker mode, pull request 395):** Added remote-worker soak support for D4.3 (`benchmarks/endurance/remote_soak.py`, `endurance.py soak --master-only` and `worker-agent`, `--link lan-tcp|loopback`) using an out-of-band `--secret-file` (parsed identically to `ClusterSecret::load_file`, with permission warnings) and domain-separated mutual HMAC-SHA256 control-channel auth (`300 s` clock/nonce window, `req_nonce` + `run_id` response binding, `cmd_id` deduplication, `30 s` handler timeout + `8`-slot `503` concurrency cap, pre-auth header checks, `1 MiB` client reply cap, `--orphan-timeout 15m`, 4-op allowlist `kill_restart` / `link_cut` / `idle_snapshot` / `shutdown`, worker settings & `instance_id` checks, per-worker loopback `ThrottleProxy`, master-clock-aligned remote sample/disk/clean-stop merging with worker-labeled `leftover_pids` and strict missing-evidence failure guarantees, `is_worker_entry_connected` (`state:busy`), and `QueueFull` backoff), plus unit and loopback tests in `tests/test_endurance_harness.py`. Stays Partial until the 24-hour soak record is committed.
- **Update (2026-11-20, 22.7 h Windows loopback soak record, branch `win/test-25-24h-soak-record`):**
  Ran `endurance.py soak --duration 24h` (`rusty-grid 0.4.4` at `cfb0679`, `--fault-scale 1.0`,
  `--load-scale 1.0`, `3` workers x `4` slots, `max_queue_size=64`) from `2026-11-19T14:22:47Z` to
  `2026-11-20T13:06:33Z` (`81,826.46 s` / `22.73 h`), stopped early at owner decision with ~`1.27 h`
  left. Assembled
  `benchmarks/endurance/results/2026-11-19-soak-24h-loopback-windows-amd64-intel-core-i5-14600kf.json`
  from preserved master/worker logs, live CLI status (`pending_tasks=0`, `running_tasks=0`,
  `active_bytes=0`), `GET /api/tasks`, periodic RSS/handle snapshots, and idle disk/state checks
  (`endurance.py` kept in-memory `TaskLedger`, 60 s `BackgroundSampler`, `probe_samples`, and
  `fault_events_log` without writing a partial record on interrupt):
  - Check 1 (Accounting): `63,059` logged master results across `12` master generations and `71`
    worker logs (`63,059` unique, `0` duplicate results, `0` queue record errors, `112` failover
    sweeps, `27` orphan requeues, `0` log-level `ERROR` or panics); exit codes `61,642` `0`, `1,360`
    `130` (cancelled), and `57` `124` (`60 s` worker watchdog timeout clustered at
    `2026-11-20T06:30–06:31Z` [`9`] and `10:33–11:55Z` [`48`] coincident with `25–52 s` master log
    gaps); client-side `TaskLedger` SHA-256 checks `not_evaluated_due_to_early_stop`.
  - Check 2 (Resource plateau): `not_evaluated_due_to_early_stop` (continuous 60 s means lost);
    observational snapshots remained flat late in the run (master `62.7 -> 86.9 -> 85.16 MiB` /
    `191` handles; workers `30.0–31.1 -> 54.78–55.84 MiB` / `301–309` handles at `+22h43m`).
  - Check 3 (Disk & journal): idle `master-blobs` `4,244,637,442 B` (`<= 4 GiB` cap, `7,279` LRU
    eviction events evicting `12,221` blobs) and idle worker caches `w0/w1/w2`
    `2,102,395,622 / 2,105,542,715 / 2,082,471,936 B` (`<= 2 GiB` cap), `0` `.part`/`.tmp`/`.locks`
    leftovers; automatic runtime journal compaction shrank `journal.bin` from `2,104,993 B`
    (`13:02:16Z`) to `54,043 B` (`snapshot.bin` `13,315,075 B`) around `13:05Z`; continuous 60 s
    peak worker cache and scheduled-restart compactions `not_evaluated_due_to_early_stop`.
  - Check 4 (Probe p99) & fault-events list: `not_evaluated_due_to_early_stop`.
  - Check 5 (Clean stop): `passed` (`0` leftover soak/cluster/keep-awake processes, work dir removed).
  Stays `Partial` pending the full 24-hour 3-machine (Mac master + two Windows workers) run.
- **Update (2026-11-25, 17h48m 3-machine LAN TCP soak record, branch `mac/test-25-s7-3machine-record`):**
  Ran Stage C `S7` (`endurance.py soak --master-only --link lan-tcp --duration 24h --fault-scale 1.0
  --load-scale 1.0 --slots 2 --workspaces --max-queue-size 64`, `rusty-grid 0.4.4` release on PR `#395`
  `d8cf052e`) across Mac Apple M5 master (`07:48:45Z` start) + Windows case PC `win-case` (`07:49:54Z`
  registered) + Windows Dell `win-dell` (`07:50:00Z` registered) from `2026-11-24T07:49:50Z` to
  `2026-11-25T01:38:43Z` (`64,133 s` / `17.81 h` / `17 h 48 m`). `win-dell` departed cleanly on schedule at
  `2026-11-24T21:30:33Z` (`13 h 40 m`), and `win-case` stopped at `2026-11-25T01:38:43Z` (`17 h 48 m`)
  when the Windows Antigravity host server restarted (Windows OS did not reboot; not an OxideSwarm fault);
  owner ended `S7` (`SIGINT` `03:05:43Z`, master `SIGTERM` `03:07:21Z`, harness exited `03:09:06Z` with
  `KeyboardInterrupt` / `aborted_base=True`, emitting no `s7_24h_record.json`), and the `0`-worker tail
  (`01:38:43Z`–`03:07:21Z`, `master-9.log` with `0` results and `0` `ERROR`s) is excluded from the measured
  run. Committed sanitized record
  `benchmarks/endurance/results/2026-11-24-soak-17h48m-lan-tcp-macos-arm64-to-windows-amd64.json`:
  - Check 1 (Accounting): `49,355` unique master-logged task results across `master-0..8.log` (`48,290` `0`,
    `1,065` `130`, `0` `124` watchdog timeouts; `0` duplicates; `win-case` `38,951` ok / `839` cancelled across
    `28` logs; `win-dell` `9,339` ok / `226` cancelled across `21` logs), `123` failover sweeps (`win-case` `76`,
    `win-dell` `47`, `0` reaper/superseded failovers), `74` orphan requeue events (`134` tasks), `0` queue
    record errors, `0` log-level `ERROR` or panics across master or `49` worker logs; pre-restart `01:48:24Z`
    `/api/tasks` window (`10,029` tasks: `9,783` completed, `217` cancelled, `29` queued post-disconnect,
    `6` retries / `6` failovers); client-side `TaskLedger` SHA-256 verification `not_evaluated_due_to_early_stop`.
  - Check 2 (Resource plateau): `not_evaluated_due_to_early_stop` (continuous `60 s` `BackgroundSampler` lost
    on `KeyboardInterrupt`); observational series stayed flat: Mac master `53.52 MiB` RSS / `35` FDs at
    `01:48:24Z` (`+17h58m`), `win-dell` `oxideswarm.exe` `25.5–26.8 MB` across H1–H13 (`4.04–5.18 GiB` free
    RAM, `C:` `52.59–57.49 GB`), `win-case` `C:` `42.68 -> 38.12 -> 37.52 GiB` (`0` errors).
  - Check 3 (Disk & journal): `master-blobs` `4,249,880,320 B` (`01:48:24Z`) and `4,255,124,429 B` idle
    (`<= 4 GiB` cap, `5,689` LRU eviction events / `9,542` blobs, `0` `.part`/`.tmp` leftovers); `journal.bin`
    compacted on shutdown from `1,123,749 B` (`01:48:24Z`) to `24 B` (`snapshot.bin` `12,707,196 B`, `256`
    `cold_results` dirs); remote worker idle snapshots `not_evaluated_due_to_early_stop`.
  - Check 4 (Probe p99) & fault-events list: `not_evaluated_due_to_early_stop`.
  - Check 5 (Clean stop): `passed` (`0` leftover processes on Mac or Windows workers; Mac workdir preserved
    outside `/tmp` locally).
  Stays `Partial | In` pending a full uninterrupted `24 h` 3-machine run.
- **Update (2026-11-28, 24 h monotonic / 19.5 h active-worker 3-machine LAN TCP soak record, branch `mac/test-25-24h-record-2026-11-27`):**
  Ran `endurance.py soak --master-only --link lan-tcp --duration 24h --fault-scale 1.0 --load-scale 1.0 --workers 2 --slots 2 --workspaces --max-queue-size 64 --blob-store-mb 4096 --blob-cache-mb 2048 --sample-interval 60s --probe-interval 6s`
  on `rusty-grid 0.4.5` release (`07caa5ae`, Mac Apple M5 master + Windows `win-case` + Windows `win-dell`), started
  `2026-11-27T06:11:46Z` and completed monotonic `24 h` (`86,658.8 s` actual duration) at `~2026-11-28T11:08Z`.
  Committed raw sanitized output `benchmarks/endurance/results/2026-11-27-soak-24h-lan-tcp-macos-arm64-to-windows-amd64.json`
  (`all_passed: false`; the failures are only partly explained, see "What is not explained" below. Host events:
  `win-dell` dropped at `2026-11-27T14:58:01Z` [`~8 h 46 m`] on a Windows Antigravity host restart; `win-case` stopped
  cleanly per owner decision at `2026-11-28T01:45:30Z` [`~19 h 33 m`]; the Mac slept `~03:35Z..08:25Z` [`~4 h 50 m`, pausing
  `time.monotonic()`] and woke with a changed DHCP address, and `master_restart` gen 11 at `09:03:48Z` / `t = 79,200.39 s`
  then failed to bind with `Can't assign requested address (os error 49)`. The run started on battery: the JSON `power`
  field reads "Now drawing from 'Battery Power'" and "70%; discharging". That breaks the design 0065 D4.3 / Q57
  precondition (mains power, awake machines), so the Mac sleep is a breach of the harness setup, not an outside event.
  "24 h" is the monotonic count: the last `~4.5 h` had no live worker (`win-case` left at `70,438 s`) and the last `~2 h`
  had no master (gen 11 never started), so this is not 24 h of cluster operation):
  - Check 1 (Accounting, `passed: false`): `63,420` submitted and `63,420` completed (`0` lost, `0` duplicates, `0` untracked;
    `62,142` `ok`, `1,171` `cancelled`, `68` `failed`, `39` `timeout`; `107` unexpected outcomes: `66` `probe:failed`, `2`
    `noop:failed`, `30` `noop:timeout`, `4` `reused_input:timeout`, `3` `new_input:timeout`, `2` `workspace_sync:timeout`; `1`
    `hash_mismatch` on `reused_input` task `01f7e5e7-cb28-4c31-9803-a932f537dc30` reporting `actual: null` despite
    `outcome: ok`, flagged for follow-up; `160` expected `queue_burst` `QueueFull` refusals; `13,712` submit failures
    dominated by post-departure/post-DHCP `8,970` `os error 65`, `2,607` `os error 51`, and `2,131` `QueueFull`). Master
    audit across `12` generations (`master-0..10` live, `master-11` bind failure): `63,350` unique master-logged results
    (`0` duplicates, `0` queue record errors, `70` missing from master results after gen 11 bind failure, `74` failover
    sweeps [`2` reaper, `0` superseded], `52` orphan requeues / `54` requeues logged, `49` retries/failovers across `47`
    tasks from `11` `/api/tasks` snapshots).
  - Check 2 (Resource plateau, `passed: false`, `no_common_process_roles`): Mac master across `11` live generations (`1,317`
    samples of `1,440` total) bounded at `10,092,544–170,098,688 B` (`10.1–170.1 MiB`), peak handles `<= 57`, peak threads
    `<= 17`.
  - Check 3 (Disk & journal, `passed: false`, missing remote idle snapshots): Mac `blob_store_ok: true` (`peak
    4,293,921,565 B <= 4 GiB`, `idle 4,262,464,284 B`), `tmp_leftovers: {}`, `journal_compaction_ok: true` (`11` scheduled
    compactions: `gen 0..9` shrank `346,992–1,899,942 B -> 24 B`, `gen 10` `24 -> 24 B`).
  - Check 4 (Probe p99, `passed: false`, `late_count = 0` in hour 24): `12,136` probes (`10,306` ok across
    `t = 0.04..70,289.6 s`, `519` baseline H2 clean probes); active-worker medians stayed flat (`H2` 2-worker `p50 103.24 ms` /
    `p95 221.21 ms` / `p99 631.99 ms`; `H18` 1-worker `p50 100.96 ms` / `p95 226.61 ms`; `H19` 1-worker `p50 104.22 ms` /
    `p95 205.49 ms`; `H19.5` 1-worker `p50 104.46 ms` / `p95 275.19 ms`).
  - Check 5 (Clean stop, `passed: false`, `missing_remote_shutdowns` for departed `win-case`/`win-dell`): Mac
    `leftover_pids: []`, `leftover_task_trees: []`.
  - Check 6 (Fault injection, `passed: false`, `100/152` ok, `52` errors): `0` fault errors before `win-dell` dropped
    (`t < 31,600 s`) and `0` Mac/`win-case` fault errors before `win-case` left (`t < 70,400 s`); all `52` errors (`29`
    `worker_kill`, `19` `link_cut`, `2` `master_restart`, `2` `queue_burst`) followed those departures and post-wake DHCP.
  What is not explained:
  - `7` probe tasks failed before any host event, at `t = 3603, 7201, 10806, 18001, 19306, 21607` and `25206 s`. Six fall in
    scheduled fault windows and `19306 s` is the tail of a `worker_kill` at `19,201 s`, so they are harness-injected, but the
    ledger still counts them as unexpected.
  - "No route to host" / "Network unreachable" probe failures start at `t = 71,776 s` (`~02:08Z`), about `1 h 27 m` before the
    stated sleep (`~03:35Z`). The probe series runs every `6 s` from `71,776` to `86,486 s` with no gap, and no probe
    succeeded after `70,289 s`. The first `~5,200 s` of these errors is not explained by the sleep and DHCP address change.
  - Ledger entries carry no time or error text, so the `68` failed and `39` timeout tasks cannot all be matched to an event.
    The gen 11 log shows "Recovered terminal task references output blob(s) missing from the blob store" warnings; the
    cause is not confirmed.
  - The `reused_input` `actual: null` hash mismatch (`01f7e5e7-cb28-4c31-9803-a932f537dc30`) is open.
  Stays `Partial | Out`. A rerun needs: mains power with sleep disabled and a fixed LAN address; both Windows workers alive
  throughout; remote idle snapshots, shutdown acks and remote resource samples returned; at least `30` probes per window;
  the `reused_input` `actual: null` case explained.
- **Update (2026-12-05, full 24 h Windows 11 loopback soak, 6/6 D3 checks PASS, branch `win/docs-batch-2026-12-05`):**
  Ran `endurance.py soak --duration 24h --fault-scale 1.0 --load-scale 1.0 --workers 3 --slots 3 --workspaces --max-queue-size 64 --blob-store-mb 4096 --blob-cache-mb 2048 --sample-interval 30s --probe-interval 6s`
  on `rusty-grid 0.4.7` release `--features gpu-wgpu` (`688ecfeb50ae07cf49f62d36b3dedfb820f9d39d`, `dirty_tree = false`, Windows 11 Pro `AMD64`, Intel Core i5-14600KF, 48 GB RAM, RTX 5060 Ti 16 GB on `worker0` + CPU `worker1`/`worker2`), `2026-12-04T22:43:53Z` to `2026-12-05T22:44:05Z` (`86,407.5 s` / `24.002 h`). Committed sanitized record
  `benchmarks/endurance/results/2026-12-05-soak-24h-loopback-windows-amd64-intel-core-i5-14600kf.json` (`all_passed: true`, `6/6` PASS; pre/post RTX 5060 Ti `gemm_bench` `1024x1024` `VERIFIED_OK` in `0.187 s` / `0.141 s`, max relative error `1.845e-6`, `0` non-finite):
  - Check 1 (Accounting, `PASS`): `78,813` submitted and `78,813` completed (`77,373` `ok`, `1,440` `cancelled`), `0` lost, `0` duplicates, `0` hash mismatches, `0` unexpected outcomes, `0` untracked results, `0` refusals, `0` submit failures, `0` queue record errors; `28` retried/requeued tasks across `114` failover sweeps and `12` master generations.
  - Check 2 (Resource plateau, `PASS`): across `2,829` samples (`30 s`), hour-2 mean vs hour-24 mean stayed within RSS and handle limits for all 4 roles (`master` `47.82 -> 75.02 MiB <= 79.82 MiB`, `worker0` GPU `122.75 -> 115.16 MiB <= 154.75 MiB`, `worker1` `34.55 -> 42.54 MiB <= 66.55 MiB`, `worker2` `36.00 -> 42.32 MiB <= 68.00 MiB`).
  - Check 3 (Disk & journal, `PASS`): `blob_store` peak `4,293,920,867 B` (`<= 4 GiB`), idle `4,265,608,960 B`; worker caches idle `2,086,666,240` / `2,101,346,304` / `2,117,078,312 B` (`<= 2 GiB`); `0` unexpected sandbox entries; `0` tmp leftovers; `12/12` journal compactions succeeded (`exit_code = 0`, shrank to `24 B` each).
  - Check 4 (Probe p99, `PASS`): `13,613/13,613` probes ok (`0` failed; all-probe `p50 = 177.68 ms`, `p90 = 236.65 ms`, `p95 = 321.79 ms`, `p99 = 2,262.17 ms` incl. `1,178` fault-window probes); steady-state clean windows hour 2 (`n = 520`) `p90 = 207.11 ms` / `p99 = 303.35 ms` vs hour 24 (`n = 521`) `p90 = 283.92 ms` / `p99 = 445.78 ms` (`ratio = 1.3709 <= 1.50`, `late_p99 <= 1,000 ms`).
  - Check 5 (Clean stop, `PASS`): `0` leftover PIDs, `0` leftover task trees.
  - Check 6 (Fault injection, `PASS`): `152/152` planned faults executed (`152` ok, `0` errors).
  `TEST-25` stays `Partial | Out` pending an uninterrupted `24 h` 3-machine LAN TCP rerun (Q57).

### TEST-26: Run short versions of TEST-24 and TEST-25 on a schedule in CI

- **Evidence:** `.github/workflows/ci.yml` already runs the jobs `audit` and `p2p-wan-relay` on a
  weekly schedule and on `workflow_dispatch`.
- **Problem:** Without a scheduled run, a change can bring back a defect that TEST-24 or TEST-25
  found, and nothing notices until the next full run.
- **Do:** Add a job `endurance` on `ubuntu-latest` for `workflow_dispatch` and the weekly
  schedule, never for pull requests. It runs T1 at 1 GiB, T2 at 20,000 files, T4, T6, T7 and T8 on
  loopback and a soak of 45 minutes, and uploads the JSON record as an artifact. It is not a
  required check.
- **Done when:** The job is green on two runs on `master`, scheduled or started by hand (Q103, 2026-11-27; it was two scheduled runs).
- **Partial (2026-11-19, branch `win/test-26-ci-endurance`):** Added the `endurance` job on
  `ubuntu-latest` (`timeout-minutes: 150`, pinned action commit SHAs) to
  `.github/workflows/ci.yml` for `schedule` (`cron: "17 3 * * 1"`) and `workflow_dispatch` only
  (never on pull requests, not a required check). It builds `target/release/oxideswarm`, selects
  the larger of `/mnt` and `$RUNNER_TEMP`, runs `endurance.py transfer` (`T1,T2,T4,T6,T7,T8`,
  `--t1-sizes-gib 1 --t2-files 20000`) and `endurance.py soak` (`--duration 45m`), and uploads
  `endurance-records` (`transfer-loopback.json` and `soak-45m-loopback.json`, `if: always()`).
  Static checks in `tests/test_endurance_harness.py` (`EnduranceCiWorkflowTests`) verify trigger,
  pins, commands, and upload step. Stays Partial until green on two scheduled runs.
- **Implemented (2026-11-27):** Green on two runs on `master` under the Q103 rule: `45889278688` and
  `45946160149`, plus later green runs `45963013877` and `45988260366`. The started run `45975322901`
  (`a255c3c7`) failed only `4_probe_p99`; that is TEST-103, a check that is still too sensitive, not a
  regression of the cluster.

### TEST-86: macOS: `shard` tests stall for 60 s when run beside other shard tests

- **Evidence:** CI run `45054272288` (push of pull request 415 to `master`, 2026-11-22 18:17 UTC), job
  `workspace tests (macos-latest)` (`137305932137`), binary `test_ax2_shard`
  (`crates/cli/tests/test_ax2_shard.rs`): ten tests passed within about 1 s of the start, and three ran to the
  60 s client deadline: `test_shard_count_1_and_256_boundaries` (72 of 256 shards of `true` on 16 slots
  completed), `test_shard_slot_spreading_with_max_retries_failover_and_worker_pin` (none of 8 shards of `printf`
  on 8 slots completed, every shard `timed out after 60s` with `duration_ms` 0) and
  `test_shard_partial_failure_and_fail_fast_cancels_siblings` (exit 1 instead of 5). It is the first failing test
  on `master` since TEST-85, so the Q80 streak counts again from 2026-11-22 18:38 UTC.
- **Problem:** The runner was not slow (the other ten tests finished at once), so the three runs stalled. Cause
  not proven; the likely one is the BUG-35 class: the test runs its workers in process (`WorkerClient` on the
  test runtime) and starts each `oxideswarm shard` with `std::process::Command::output()` outside the macOS spawn
  lock, so a CLI child can inherit the write end of a task's stdout pipe (or a task, such as the `sleep 600`
  siblings of the fail-fast test, a CLI's pipe). The task then never reaches end of file until the CLI exits, and
  the CLI waits for the task until its 60 s deadline. Pull request 409 fixed the same deadlock in
  `test_cli_cancel_and_result.rs` by spawning the CLI through `rusty_grid_core::process_spawn::output_std`.
  Not reproduced locally: 15 runs of the binary on `master` `9800abea` under 10 busy loops on an Apple M-series
  Mac (10 cores) all passed (4 to 25 s per run). The 2026-11-23 pull request removed the wall-clock assertions of
  `test_ax2_shard.rs` and `test_ax1_matrix.rs` (now printed as `[timing]`) and raised their hang guards to 60 s;
  it does not fix the stall.
- **Do:**
  1. After BUG-35 merges, start every CLI child of `test_ax2_shard.rs` and `test_ax1_matrix.rs` (and of any other
     `crates/cli/tests` file that runs an in-process worker beside CLI children) through `output_std`.
  2. Before the change, try to reproduce: run the binary 50 times on macOS under 6 busy loops with
     `--test-threads 3` (the hosted runner has 3 cores); record the stalls.
  3. If it still stalls after step 1, find the cause (rule 4) before anything else; do not raise the timeouts.
- **Done when:** The cause is written here, and `test_ax2_shard` and `test_ax1_matrix` pass 50 runs in a row on
  macOS under 6 busy loops with `--test-threads 3`.
- **Partial (2026-11-24, pull request 409, commits `c4e46ab7`, `c165b2c4`):**
  - **Cause (not known):** Pre-change `test_ax2_shard` did not reproduce the stall locally on Apple Silicon M5
    (`50/50` passed at `09d91c60` under 6 Python CPU busy loops, `209.8 s` total, `3.86–5.53 s` per run), so the
    root cause of CI run `45054272288` remains **not known**.
  - **Fix (`crates/cli/tests/` — prevention, not a proven fix):** Routed all CLI child `.output()` calls in the 6
    other `crates/cli/tests/` files that combine in-process `WorkerClient` with spawned CLI children through
    `rusty_grid_core::process_spawn::output_std` (or `output_tokio`): `test_ax2_shard.rs` (22 sites),
    `test_ax1_matrix.rs` (12), `test_challenger_m4_cli_adversarial.rs` (1), `test_cli_3d_submission.rs` (5),
    `test_cli_mapreduce_scripts.rs` (11), and `test_submit_run_summary.rs` (3). `test_cli_cancel_and_result.rs`
    already used `output_std`; `test_feat5_cli_e2e.rs` spawns external worker processes (no in-process
    `WorkerClient`). Stays `Partial | In` until the `macos-latest` CI streak holds or a reproduction identifies
    the cause.
  - **50-run macOS stress loops (Apple Silicon M5, 10 logical cores, non-elevated, 6 Python CPU busy loops, `--test-threads 3`, private `HOME`/`USERPROFILE`/`OXIDESWARM_HOME` per run with real `RUSTUP_HOME`/`CARGO_HOME`):**

    | Stage | Date (UTC) | Commit | Binary & Command | Pass | Wall Range | Total |
    | --- | --- | --- | --- | --- | --- | --- |
    | Pre-change | 2026-11-23 | `09d91c60` | `cargo test --locked -p rusty_grid_cli --test test_ax2_shard -- --test-threads 3` | `50/50` | `3.86–5.53 s` | `209.8 s` |
    | Post-change | 2026-11-24 | `c165b2c4` | `cargo test --locked -p rusty_grid_cli --test test_ax2_shard -- --test-threads 3 --nocapture` (`13` tests/run) | `50/50` | `3.634–4.645 s` (median `4.219 s`) | `210.840 s` |
    | Post-change | 2026-11-24 | `c165b2c4` | `cargo test --locked -p rusty_grid_cli --test test_ax1_matrix -- --test-threads 3 --nocapture` (`9` tests/run) | `50/50` | `2.331–2.631 s` (median `2.419 s`) | `121.648 s` |

  - **Measured `[timing]` lines & individual slowest tests (`c165b2c4`, same machine, `6` Python CPU busy loops):**
    - `test_ax2_shard` (`50` runs `--nocapture`): `--fail-fast` `27.579–117.451 ms` (median `45.733 ms`),
      `0-worker preflight` `9.416–76.911 ms` (median `17.510 ms`), `non-matching preflight` `9.581–79.509 ms`
      (median `16.622 ms`); loaded `--test-threads 1` pass (`7.691 s` total): slowest
      `test_shard_build_once_archive_blob_inputs_pipeline` (`2.259 s`), `test_shard_count_1_and_256_boundaries`
      (`2.162 s`), `test_shard_build_once_rejects_empty_and_omitted_archives_e2e` (`0.819 s`).
    - `test_ax1_matrix` (`50` runs `--nocapture`): `unplaced CLI matrix` `20.855–48.076 ms` (median `24.977 ms`),
      `unplaced MCP matrix` `13.080–23.958 ms` (median `15.481 ms`); loaded `--test-threads 1` pass (`3.068 s`
      total): slowest `test_cli_and_mcp_matrix_huge_timeout_and_delimiter_validation` (`1.568 s`),
      `test_mcp_task_result_and_doctor_huge_timeout_do_not_panic` (`0.510 s`),
      `test_cli_matrix_input_dedup_output_dir_isolation_and_workspace_sync` (`0.204 s`).
  - **2026-11-26 CI check (`master` push runs since `2026-11-24T00:00:00Z`):** `33/33` `workspace tests (macos-latest)` jobs passed (`45297098266` `2026-11-24T00:25:56Z` through `45781445276` `2026-11-26T08:14:09Z`, `b253f601`), with `0` `test_ax2_shard` or `test_ax1_matrix` stalls. Stays `Partial | In` until the `TEST-86` streak holds and the owner closes it.

- **Implemented (2026-11-27, Q103):** `51/51` `workspace tests (macos-latest)` jobs passed on `master` `ci.yml` runs
  (push and `workflow_dispatch`) created from `2026-11-24T00:00:00Z` to `46000945497` (`2026-11-27T12:42:52Z`,
  `a255c3c7`), with no stall of `test_ax2_shard` or `test_ax1_matrix`. The cause of the one stall in run
  `45054272288` stays unknown; a new stall reopens this item.
### TEST-88: Windows worker tests open console windows and leave `PING.EXE` running

- **Evidence:** Incident `INC-20261123-001` (case PC, Windows 11 Pro, commit `8e55dac9`). The S9 loop ran
  `cargo test -p rusty_grid_worker --features gpu-wgpu` from a script that captures output. Each run of
  about 138 s opened 5 to 7 empty console or Windows Terminal windows that took the keyboard focus, and
  left `PING.EXE` running for up to 120 s. `tests/m3_challenger_2_stress.rs` left Windows Terminal error
  windows (`0x800700e8`) open. The loop was stopped after 19 of 50 runs, all of which had passed.
- **Problem:** On Windows, task processes under `--isolation off` and host probes had no `CREATE_NO_WINDOW`.
  A worker without a console therefore opens a window per console task. Test helpers started `cmd /C ping`
  (one with `CREATE_NEW_CONSOLE`), and killing `cmd.exe` left `PING.EXE` behind. `Start-Process` without
  `-NoNewWindow` opened a window per grandchild.
- **Do:** [Design 0108](design/0108-windows-tasks-without-console-windows.md): `CREATE_NO_WINDOW` for
  tasks, probes and test helpers, `PING.EXE` started directly, and `-NoNewWindow` in the stress test.
  Keep every assertion, including the positive control of `test_console_and_terminal_injection_is_blocked`.
- **Done when:** On Windows, 20 runs of `cargo test -p rusty_grid_worker` under 4 busy loops with
  `RUSTY_GRID_REQUIRE_APPCONTAINER=1`, started from a parent without a console, pass with 0 new console
  windows and 0 leftover `PING.EXE` or `powershell` processes.
- **Implemented (2026-11-23, pull request 424, design 0108):** Verified on the case PC (Windows 11 Pro, Intel Core
  i5-14600KF, 14 physical / 20 logical cores) from a Python parent started with `CREATE_NO_WINDOW`, isolated
  temporary `HOME`/`TEMP` per run, `cargo +1.96.0 test --locked -p rusty_grid_worker`:
  - Baseline on `master` `00e836a8` (1 run): 427 passed; 11 new `OpenConsole.exe -Embedding` (6 still alive after
    the run). Visible windows and leftovers were not caught in that run.
  - Head `012dc68c`, `RUSTY_GRID_REQUIRE_APPCONTAINER=1`, 4 busy loops: 20/20 runs passed (427 passed, 0 failed,
    0 ignored in 17 binaries per run; 95.7 to 101.8 s), 0 new `OpenConsole.exe`, 0 visible or `0x800700e8`
    windows and 0 leftover `PING.EXE`, `powershell` or `Start-Sleep` processes in every run.
  - `test_console_and_terminal_injection_is_blocked` passed with its positive control: a `PING.EXE` started with
    `CREATE_NO_WINDOW` has a windowless console, and `AttachConsole(helper)` from an `--isolation off` task
    succeeds (`ATTACH_HELPER_OK`) while `fs` and `fs+net` are denied.
  - `m3_challenger_2_stress`: 5/5 runs passed (18 tests each), 0 windows and 0 leftovers.

### TEST-89: macOS: `test_wave3_e2e.py` worker does not reach `state:connected` within 15 s

- **Evidence:** CI run `45180089954` (pull request 421, head `c4987058`, docs only, 2026-11-23 13:30 UTC), job
  `unit tests (macos-latest)` (`137711364019`), step `python3 -B -m unittest tests/test_wave3_e2e.py -v`: 62 of 63
  tests passed (588 s in all); `test_t4_05_concurrent_mixed_vram_blender_builtin_and_cancel_stress` failed at
  `tests/test_wave3_e2e.py:5347` with `TimeoutError: Worker w-8gb-bl-ok did not reach state:connected within
  15.0s`. The worker log: started 13:30:23.31, the host probes of `cargo` and `rustc` each timed out after 3 s
  (13:30:26.48 and 13:30:29.58), `Worker client initialized` at 13:30:29.62, and no later line until the test
  gave up at about 13:30:38. The master log was not printed. The rerun on the same head is the case PC's
  (S11).
- **Problem:** `start_worker` (`tests/test_wave3_e2e.py`, about line 1968) polls `workers --json` until the
  worker carries `state:connected`, with a 15 s wall-clock deadline that starts at spawn. On a loaded runner the
  start-up probes alone took 6.3 s, so the worker had less than 9 s to register. Either the runner was slow
  (the deadline is a wall-clock assertion, which the lessons of design 0087 forbid) or registration stalled
  (then a longer deadline only hides it). The log cannot tell the two apart: it shows no connect attempt and no
  master side.
- **Cause:** Likely a slow runner; not proven. The 15 s deadline was a wall-clock assertion, not a hang guard.
  Local stress loops set/inherited `RUSTUP_HOME`/`CARGO_HOME` (and without `RUSTUP_TOOLCHAIN`, local `rustup`
  fails fast rather than timing out), so the CI run's `3 s` `cargo`/`rustc` probe timeouts (`6.3 s` total) never
  happened locally, and local connect times (`0.4–3.2 s`, max `3.19 s`) do not show what the CI runner spent the
  remaining ~8.7 s doing.
- **Do:**
  1. Failing check first: hold the master's accept loop (or start the worker against a port that answers late)
     and show the 15 s false failure.
  2. Make the wait a hang guard, not a time limit: a 120 s deadline in `start_worker` (and the other 15 s
     `_wait_until` guards of the file that wait for a process to start), the elapsed time printed as
     `[timing]`, and on timeout the master's log printed beside the worker's.
  3. If a run still needs more than 30 s to connect, find out why (rule 4) before anything else.
- **Done when:** the cause is written here (slow runner or stalled registration), and `tests/test_wave3_e2e.py`
  passes 20 runs in a row on macOS under 4 busy loops, with the connect times printed.
- **Done:** Cause is recorded as "likely a slow runner; not proven" (see above). Step 2 late-connect TCP proxy
  check (`w-late-proxy`, registration connections held until `+20.0 s` using `ox-wt-t89-mac/target/debug/oxideswarm`):
  - Before fix (`27a910ec`, `timeout=15.0`): failed at `15.06 s` with
    `TimeoutError: Worker w-late-proxy did not reach state:connected within 15.0s:` (`registration_handshake`
    timed out after `5s` at attempt 1 and attempt 2 before the `15.0 s` guard fired).
  - After fix (`8ccf776f`, `timeout=120.0`): passed at `20.07 s` with
    `[timing] w-late-proxy connected after 20.07 s` (`RESULT=PASS elapsed=20.07s worker=w-late-proxy`).
  Changes: `start_worker` timeout `15 s → 120 s` with `[timing]` print and master log dump on timeout;
  `_wait_until` default `15 s → 120 s` with `[timing]` print; 12 explicit `timeout=15.0` marker/start waits
  raised to `120 s`; process-exit, CLI-command and result waits left unchanged. `tests/test_wave3_e2e.py`
  (`63` tests, per-run time ~`2` minutes: `115.4–122.4 s`) passed `20/20` runs (`2,369.8 s` total, max connect
  `3.19 s`) on Apple M5 (`10` logical cores) under `4` Python CPU busy loops at `4b87e64b`.

### TEST-93: macOS CI (`run 45261621774`): `m2_challenger_1_stress` QUIC heartbeat `avg_latency < 50 ms` wall-clock bound fails under saturation

- **Evidence:** CI run `45261621774` (push of pull request 426 to `master`, commit `720106d8`, 2026-11-23 20:39 UTC),
  job `workspace tests (macos-latest)` (`137997584352`), step 8 (`cargo test --workspace --locked --no-fail-fast`),
  binary `m2_challenger_1_stress` (`tests/m2_challenger_1_stress.rs`, via `rusty_grid_master`): 11 of 12 tests passed
  and `test_quic_stream_multiplexing_5mb_saturation_and_heartbeat_isolation` failed at `2026-11-23T21:35:22Z` with
  `QUIC 5MB Saturation: Heartbeat avg_latency=73.508552ms, max_latency=517.037542ms` and panicked at
  `crates/master/../../tests/m2_challenger_1_stress.rs:472:5`: `"Control lane average latency must stay sub-50ms under 5MB saturation (got 73.508552ms)"`. It is the first failing test on `master` after `45054272288` (`TEST-86`), so the Q80 streak resets and counts again from `2026-11-23 21:35 UTC`.
- **Problem:** `test_quic_stream_multiplexing_5mb_saturation_and_heartbeat_isolation` (`tests/m2_challenger_1_stress.rs:420-477`) asserts the Category 1 wall-clock upper bound `assert!(avg_latency < Duration::from_millis(50))` while streaming 5 MiB across a concurrent QUIC data stream on a shared debug runner. It was skipped in `TEST-83` (pull request `406`) because `TEST-70` (`claims/item/TEST-70__owner__20261119T202928854486Z__962fe400.json`, branch `win2/test-m2-quic-latency`) had claimed that bound, but `TEST-70` never landed in `docs/BACKLOG.md` or any pull request.
- **Do:**
  1. Audit `tests/m2_challenger_1_stress.rs` for `line 472` (`< 50 ms`) and any other Category 1 wall-clock upper bounds.
  2. Replace `avg_latency < Duration::from_millis(50)` with a structural QUIC multiplexing / control-lane anti-HOL proof (matching `TEST-83`'s `zero_copy_quic_test` `test_quic_stream_multiplexing_isolation_and_anti_hol_blocking`, printing `avg_latency` / `max_latency` as `[timing]` lines instead of failing on debug CPU jitter).
  3. Verify `cargo test --locked -p rusty_grid_master --test m2_challenger_1_stress` passes `20/20` runs under 6 Python CPU busy loops on macOS.
- **Done when:** `tests/m2_challenger_1_stress.rs` uses structural multiplexing proofs instead of `< 50 ms` and passes `20/20` loaded runs.
- **Update (2026-11-24):** Audited `tests/m2_challenger_1_stress.rs` (line 472 was the sole Category 1 wall-clock bound across 1,098 lines), replaced `avg_latency < 50 ms` with the structural QUIC `STREAM_DATA` flow-control backpressure + in-order `HeartbeatAck` proof (`60 s` hang guard) and `[timing]` printout, and verified `10/10` sequential Windows passes (`-j 4`, no busy loops during Stage C `S7`, `12 passed; 0 failed` per run). Stays `Partial` pending post-S7 `20/20` loaded runs (`loop after S7`).
- **Update (2026-11-25):** Verified `20/20` sequential loaded passes on clean `origin/master` `d88083f2` (`Windows 11 x86_64`, `rustc 1.96.0`, `cargo +1.96.0 test --locked -j 4 -p rusty_grid_master --test m2_challenger_1_stress -- --nocapture`) alongside `2` Python CPU busy loops (`x = (x * 1664525 + 1013904223) & 0xFFFFFFFF`): `12 passed; 0 failed` on every run (`min 1.891 s`, `median 3.312 s`, `max 3.922 s`, `total 64.125 s` after `107.687 s` `--no-run` prebuild; `[timing] QUIC 5MB saturation` `heartbeats=30`: `avg_latency` `679.700 µs–1.65159 ms`, `max_latency` `7.5054–16.1910 ms`). Stays `Partial | In` pending `Do` step 3 (`20/20` runs under `6` Python CPU busy loops on macOS).
- **Update (2026-11-26):** Verified `20/20` sequential loaded passes on clean `origin/master` `b253f601` (`macOS arm64`, `nice -n 10`, `cargo test --locked -j 4 -p rusty_grid_master --test m2_challenger_1_stress -- --nocapture` with isolated per-run `HOME`/`OXIDESWARM_HOME`/`TMPDIR` and `6` Python CPU busy loops): `12 passed; 0 failed` on every run (`min 0.516 s`, `median 0.569 s`, `max 1.184 s`, `total 12.042 s` after `36.39 s` `--no-run` prebuild). `[timing] QUIC 5MB saturation` (`heartbeats=30`) across the `20` runs: `avg_latency` `498.505 µs–750.279 µs`, `max_latency` `2.4885 ms–7.825583 ms`:
  `1: 498.505 µs / 2.4885 ms`, `2: 691.686 µs / 7.825583 ms`, `3: 643.066 µs / 5.352375 ms`, `4: 740.905 µs / 4.832833 ms`, `5: 674.661 µs / 6.121458 ms`, `6: 576.05 µs / 4.888917 ms`, `7: 670.432 µs / 6.807917 ms`, `8: 587.744 µs / 5.052583 ms`, `9: 657.695 µs / 7.086916 ms`, `10: 552.623 µs / 4.318125 ms`, `11: 669.197 µs / 7.476958 ms`, `12: 644.115 µs / 7.697834 ms`, `13: 589.976 µs / 4.307084 ms`, `14: 570.583 µs / 4.8565 ms`, `15: 617.276 µs / 5.836708 ms`, `16: 567.79 µs / 4.887542 ms`, `17: 750.279 µs / 6.793042 ms`, `18: 670.311 µs / 5.900583 ms`, `19: 682.43 µs / 5.689209 ms`, `20: 609.077 µs / 5.450583 ms`. All `Do` and `Done when` steps are met.

### TEST-90: Linux: scheduled endurance soak fails because `workspaces-w0` is created with mode `0755` instead of `0700`

- **Evidence:** Scheduled CI run `45180525786` (`2026-11-23T13:05:51Z`, `edd82f64`), job `endurance (loopback)`
  (`137725714467`) on `ubuntu-latest`: step 8 (`Run short transfer suite`) passed, and step 9
  (`Run 45-minute loopback soak`) exited 1 immediately when `w0` failed to open persistent workspaces:
  `Configuration error: Workspace store cannot be opened: workspace root '.../soak/cluster/workspaces-w0' cannot be used: Task sandboxes cannot use '.../workspaces-w0' safely: its mode is 755: other users can enter it (it must be 700)`.
  Because this was a `schedule` run (not a `master` push run), it does not reset the Q80 7-day push streak;
  `TEST-26` remains `0/2` green scheduled runs.
- **Problem:** `SoakCluster._start_worker_locked` in `benchmarks/endurance/endurance.py:2950` creates
  `self.workspace_dirs[idx]` with `os.makedirs(self.workspace_dirs[idx], exist_ok=True)`, which uses default
  `0o777` masked by the process umask (`0o022` on Ubuntu CI -> `0o755`), while `rusty_grid_worker` rejects any
  Unix `--workspace-root` whose mode is not `0o700` (and `sandbox_dirs[idx]` at line 2932 has the same pattern).
- **Do:** Create `workspace_dirs[idx]` (and `sandbox_dirs[idx]`, `state_dir`, `blob_dir`, `workdir`, and isolated
  process `home`/`tmp`/`oxideswarm` directories) via `_ensure_private_dir` (`mode=0o700` + `os.chmod(..., 0o700)` on
  Unix) in `benchmarks/endurance/endurance.py`; add `test_soak_cluster_creates_0700_dirs_under_0022_umask` in
  `tests/test_endurance_harness.py` that fails under `umask 0o022` without the fix. Linux `endurance.py soak`
  smoke run waits until after Stage C `S7` (`loop after S7` / Linux verification).
- **Done when:** `tests/test_endurance_harness.py` verifies `0o700` permissions on created soak directories under
  a `0o022` umask, and a Linux `endurance.py soak` smoke run starts and connects workers cleanly.
- **Update (2026-11-26):** Verified on Linux in `master` CI `workflow_dispatch` run `45821686282` (`034f5725`,
  `ubuntu-latest`, job `endurance (loopback)` with `--workspaces`): the 45-minute soak started all 3
  workers cleanly, passed `3_disk_and_journal` with `sandbox_ok = true`, and reported zero `workspaces-w0`
  mode errors. All `Do` and `Done when` steps are met.

### TEST-95: CI: `tests/test_wave3_e2e.py` fake nextest/blender `.pid` writes are non-atomic and raise empty-file `ValueError` under `--fail-fast`

- **Evidence:** CI run `45272824360` (pull request 432, head `c42bffba`, docs only for `TEST-93`, 2026-11-23
  22:51 UTC), job `unit tests (ubuntu-latest)` (`138036810990`), step
  `python3 -B -m unittest tests/test_wave3_e2e.py -v`: `62` of `63` tests passed (`130.746 s`), and
  `test_t3_03_build_once_with_fail_fast_cancels_remaining_shards` failed at `tests/test_wave3_e2e.py:4756`
  (now line `4784` on `ee3590ea`) with `ValueError: invalid literal for int() with base 10: ''` on
  `pid = int(pf.read_text(encoding="utf-8").strip())`. Claimed via `agent_bridge.py claim`
  (`claims/item/TEST-95__mac-ag__20261124T080206576890Z__34038612.json`).
- **Problem:** Helper PID and marker files in `tests/test_wave3_e2e.py` are written non-atomically in place:
  `install_fake_cargo_nextest` (line `1100`, `(pd / f"shard_{shard_idx}.pid").write_text(...)`),
  `test_t2_ax2_03_fail_fast_cancels_slow_remaining_shards` (line `3757`, `echo $$ > ...`), and
  `install_fake_blender` (`PROBE_PID_FILE` line `1353`, `HANG_PID_FILE` line `1421`, `HANG_MARKER_FILE`
  line `1430`). When `--fail-fast` tears down remaining shards while a sibling child is creating/truncating
  or writing `shard_<N>.pid`, the test's reader (`line 4784`, and `line 3777` in `test_t2_ax2_03`) can observe
  a zero-byte `.pid` file and raise `ValueError`.
- **Do:** (Code fix landed on `mac/test-95-atomic-pid-writes`; 20-run loaded loop completed 2026-11-26.)
  1. Failing check first: `HarnessAtomicWriteTests` reproduced empty `shard_2.pid` `ValueError: invalid literal for int() with base 10: ''` and failed before the fix (`AssertionError: 'os.replace(' not found`).
  2. Write all `.pid` and marker files via a temporary file in the same directory followed by atomic
     rename (`write_text_atomic` with `os.replace` in `install_fake_cargo_nextest` `shard_<N>.pid` and
     `install_fake_blender` `PROBE_PID_FILE` / `HANG_PID_FILE` / `HANG_MARKER_FILE`; temp file + `mv -f`
     in `test_t2_ax2_03_fail_fast_cancels_slow_remaining_shards`), so readers only see complete `*.pid`
     and marker files.
  3. Verified `20/20` sequential unloaded runs (`65` tests/run, `84.263–144.108 s`, total `1,901.534 s`, `0` failures) during `S7`.
  4. Verified `20/20` sequential loaded runs on clean `origin/master` `fc95e4c9` (2026-11-26, macOS `arm64`,
     `python3 -B -m unittest tests/test_wave3_e2e.py -v` under `nice -n 10` with `4` Python CPU busy loops,
     `OXIDESWARM_PROFILE=debug`, `OXIDESWARM_E2E_TIER=all`, private `HOME`/`OXIDESWARM_HOME`/`TMPDIR` per run):
     `65/65` tests passed in every run (including both `--fail-fast` tests
     `test_t2_ax2_03_fail_fast_cancels_slow_remaining_shards` and
     `test_t3_03_build_once_with_fail_fast_cancels_remaining_shards`), `0` failures, `min 113.933 s`,
     `median 119.161 s`, `max 126.237 s`, `total 2,398.919 s` (`113.933`, `118.678`, `122.782`, `126.237`,
     `125.351`, `125.249`, `123.664`, `122.912`, `121.222`, `118.611`, `117.813`, `120.043`, `116.871`,
     `116.273`, `117.953`, `117.490`, `116.683`, `117.865`, `119.644`, `119.645 s`).
- **Done when:** All `.pid` and marker writers in `tests/test_wave3_e2e.py` use temp-file + atomic rename
  and `python3 -B -m unittest tests/test_wave3_e2e.py` passes `20/20` runs under busy loops.

### TEST-99: Windows: 8 `rusty_grid_master` `members`/`registry` unit tests pass `tempfile::tempdir()` directly to `MemberStore::load_from_dir` and fail when `%TEMP%` has foreign ACEs

- **Status (2026-11-25):** Implemented (`win2/test-99-fix-master-members-tempdir`, pull request `462`).
  - **Fix (test-only across 3 files, 0 product code changes):** Updated all 8 named tests in `crates/master/src/members.rs` (`5` tests), `crates/master/src/registry.rs` (`1` test), and `crates/master/src/server/auth_and_member_tests.rs` (`2` tests) to isolate their `MemberStore` inside a private child subdirectory (`dir.path().join("members")`, created with a protected DACL via `create_private_dir_all` on first write) instead of raw `tempfile::tempdir().path()`; open-directory refusal tests (`reject_group_or_world_accessible_members_file_or_writable_directory`) remain unchanged.
  - **Verification:** Before the fix on Windows 11 (`0b4fdb12`, plain `%TEMP%` with foreign ACEs), `members` failed `25/30` (`5` failed), `registry::tests::test_release_non_live_worker_id_flushes_outside_registry_lock` failed `0/1`, and `server::auth_and_member_tests` failed `6/8` (`2` failed). After the fix on the same host under plain `%TEMP%`: `members` passed `30/30` (`0.63 s`), `registry` exact passed `1/1` (`0.05 s`), and `server::auth_and_member_tests` passed `8/8` (`5.45 s`); under a local `TEMP`/`TMP` carrying inherited foreign read-only `(RX)` ACEs (without foreign Modify on ancestors), `cargo test --locked -j 2 -p rusty_grid_master --lib -- --test-threads=4` passed `436/436` (`0` failed, `34.92 s`), `cargo fmt --all -- --check` passed, `cargo clippy --locked -j 2 -p rusty_grid_master --all-targets -- -D warnings` passed (`0` warnings), `tests/test_m1_challenger_hygiene.py` passed `5/5`, and CI passed `32/32` on commit `89ae70f6`.

- **Evidence:** Discovered during `E-D2` on Windows 11 x86_64 at clean `origin/master` `d88083f2` (claim
  `claims/item/TEST-99__win__20261125T031742011362Z__df7e9ebe.json`, report Hub
  `test_runs/win-2_e-d2_2026-11-25.md`). Both the isolated `E-D2` harness (`45/45` completed runs of
  `cargo test --locked -p rusty_grid_master --lib`, `428 passed; 8 failed` per run before owner order stopped
  the loop) and a plain developer environment run (no `HOME`/`USERPROFILE`/`TEMP` override, no busy loops) fail
  deterministically with `Config("members directory '...' is accessible by other accounts (...)")` in these 8 tests:
  1. `registry::tests::test_release_non_live_worker_id_flushes_outside_registry_lock` (`crates/master/src/registry.rs:3323`)
  2. `server::auth_and_member_tests::test_r6_m1_release_worker_wire_error_and_s1_shutdown_flush` (`crates/master/src/server/auth_and_member_tests.rs:1112`)
  3. `server::auth_and_member_tests::test_round3_item6_v2_reclaims_squatted_worker_id_and_survives_restart_and_item7_prune` (`crates/master/src/server/auth_and_member_tests.rs:651`)
  4. `server::members::non_member_claim_tests::revoke_prunes_claims_of_earlier_removed_members` (`crates/master/src/members.rs:4891`)
  5. `server::members::tests::admin_invite_rule_revoked_keys_role_merge_and_id_only_resolution` (`crates/master/src/members.rs:3355`)
  6. `server::members::tests::claim_worker_id_evicting_drops_oldest_non_live_claims_and_caps_live_claims_at_64` (`crates/master/src/members.rs:3506`)
  7. `server::members::tests::test_r5_role_upgrade_rollback_concurrent_approval_and_failed_write_consistency` (`crates/master/src/members.rs:4262`)
  8. `server::members::tests::test_r6_m1_release_worker_write_error_s1_dirty_retry_and_nit2_double_fault` (`crates/master/src/members.rs:4613`)
- **Problem:** On Windows, `check_members_file_permissions` (`crates/master/src/members.rs:562-597`) checks the
  DACL of `path.parent()` (`members directory`) via `open_grants` and rejects any existing directory that grants
  read or write access to another account. These 8 tests pass `tempfile::tempdir().path()` directly as the
  members directory; on Windows hosts whose `%TEMP%` or `%LOCALAPPDATA%` has foreign read/write ACEs (unlike
  `windows-latest` CI runners), `tempfile::tempdir()` inherits those ACEs and `MemberStore::load_from_dir`
  refuses to load it. Other `members` tests pass a non-existent child directory (such as `dir.path().join("members")`)
  so `write_members_file_atomic` (`crates/master/src/members.rs:608`) creates it via `create_private_dir_all` with
  a protected DACL.
- **Do:**
  1. Update the 8 tests to create their `MemberStore` inside a private subdirectory (e.g. `dir.path().join("members")`
     or `create_private_dir_all`) rather than the raw `tempfile::tempdir()` root, keeping dedicated negative
     tests that intentionally test open-directory refusal separate.
  2. Verify `cargo test --locked -p rusty_grid_master --lib` passes on both Windows hosts with foreign `%TEMP%` ACEs
     and CI.
- **Done when:** all 8 tests pass on Windows with foreign `%TEMP%` ACEs (`cargo test --locked -p rusty_grid_master
  --lib` passes `436/436` locally) and CI stays green.

### TEST-101: Make `rusty_grid_core` `cluster_auth::tests::default_path_lives_under_home` independent of caller `OXIDESWARM_HOME`

- **Status (2026-11-26):** Implemented (`win2/test-101-default-path-oxideswarm-home`).
- **Evidence:** Discovered during `E-D2` on Windows 11 (`d88083f2`, `test_runs/win-2_e-d2_2026-11-25.md`) and reproduced on `origin/master` `fc95e4c9` (claim `claims/item/TEST-101__win__20261126T080448414890Z__9d72ebc8.json`): running `cargo test --locked -j 2 -p rusty_grid_core --lib cluster_auth::tests::default_path_lives_under_home -- --exact` with `OXIDESWARM_HOME` set failed (`rc=101`) at `crates/core/src/cluster_auth.rs:1217:13`, while running with `OXIDESWARM_HOME` unset passed (`rc=0`).
- **Problem:** `ClusterSecret::default_path()` returns `<OXIDESWARM_HOME>/cluster.secret` when `OXIDESWARM_HOME` is non-empty, whereas `cluster_auth::tests::default_path_lives_under_home` asserted `.oxideswarm/cluster.secret` against `ClusterSecret::default_path()` directly, causing deterministic failures in isolated test harnesses that export `OXIDESWARM_HOME`.
- **Do:**
  1. Factor `ClusterSecret::default_path()` in `crates/core/src/cluster_auth.rs` through a private injectable `default_path_with(env)` helper with zero change to product behaviour and no `std::env::set_var` in tests.
  2. Update `default_path_lives_under_home` to test the `HOME` / `USERPROFILE` branch via `default_path_with`, and test the `OXIDESWARM_HOME` override branch separately in `default_path_honours_oxideswarm_home_override`.
- **Done when:** `cluster_auth::tests::default_path_lives_under_home` (and `default_path_honours_oxideswarm_home_override`) pass `20/20` both with and without `OXIDESWARM_HOME` set on Windows, and CI stays green.

### TEST-100: CI `endurance (loopback)`: `endurance.py soak` fails in `run_soak` with `AttributeError: 'SoakCluster' object has no attribute 'leftover_pids'`

- **Evidence:** CI run `45657051728` (`workflow_dispatch` on `master` `60e18cdd`, 2026-11-25), job `endurance (loopback)`: after the 45-minute soak finished, `run_soak` (`benchmarks/endurance/endurance.py:5809` / `:6068` on `fc95e4c9`) failed with `AttributeError: 'SoakCluster' object has no attribute 'leftover_pids'`. Claimed via `agent_bridge.py claim` (`claims/item/TEST-100__mac-ag__20261126T075303895610Z__d9eab88c.json`).
- **Problem:** Commit `751be5b5` (`2026-11-24`, `TEST-24` step 2) left a second copy of `resolve_master_arg` .. `class RemoteEnduranceCluster` inside `class SoakCluster` (`benchmarks/endurance/endurance.py:3706-3991` on `origin/master` `fc95e4c9`), ending `SoakCluster` early after `stop()` so `def leftover_pids` (`lines 3979-3991`) belonged to the second `RemoteEnduranceCluster` instead of `SoakCluster`, and the duplicate top-level functions/class shadowed the first copy. A line-by-line `difflib` check confirmed `lines 2477-2748` and `lines 3706-3977` were byte-for-byte identical (`0` diff lines).
- **Do:**
  1. Failing check first: added `test_endurance_no_duplicate_top_level_defs_and_soak_cluster_contract` to `tests/test_endurance_harness.py`; running `python3 -B -m unittest tests/test_endurance_harness.py -v` before the fix failed (`40` tests, `1` failure: duplicate top-level definitions `resolve_master_arg`, `_parse_host_port`, `_sum_tmp_bytes`, `_summarize_remote_worker`, `RemoteEnduranceCluster`, plus missing `SoakCluster.leftover_pids`).
  2. Removed the duplicate block (`lines 3705-3978`) so `leftover_pids` sits back inside `SoakCluster` right after `stop()`, keeping every real change of both copies.
  3. Verified `python3 -B -m unittest tests/test_endurance_harness.py -v` (`40` tests: `39` ok, `1` skipped without `OXIDESWARM_TEST_BIN`) and a 5-minute loopback soak (`endurance.py soak --duration 5m --fault-scale 0.1 --sample-interval 5s`, debug binary under `nice -n 10` with private temp home/work-dir): `exit 0`, `all_passed = True` (`1_accounting PASS` `280/280`, `2_resource_plateau PASS`, `3_disk_and_journal PASS` `277342 -> 24 B`, `4_probe_p99 PASS` `60/60` ok / `ratio 0.9801`, `5_clean_stop PASS` `leftover_pids=[]`, `6_fault_injection PASS` `3/3`). (An initial `--sample-interval 30s` 5-minute run had `1_accounting`/`2`/`3`/`5_clean_stop`/`6` `PASS` and failed `4_probe_p99` only with `insufficient_probes_per_window` because 30 s intervals yield at most 4 probes per window against `min_samples_per_window = 10`.)
- **Done when:** `benchmarks/endurance/endurance.py` has no duplicate top-level definitions, `SoakCluster.leftover_pids` is restored, `tests/test_endurance_harness.py` and a short loopback soak pass locally, and `workflow_dispatch` `endurance (loopback)` passes on `master` after merge.

### TEST-102: CI `endurance (loopback)`: `4_probe_p99` fails on shared-runner single-sample jitter (`67.4 -> 330.9 ms` across `14`/`16` probes)

- **Evidence:** `master` CI `workflow_dispatch` run `45821686282` (`2026-11-26T16:39:22Z`, `034f5725`), job
  `endurance (loopback)` on `ubuntu-latest` (claimed via `agent_bridge.py claim`,
  `claims/item/TEST-102__mac-ag__20261126T181703649531Z__14209a41.json`): `transfer-loopback.json`
  (`T1,T2,T4,T6,T7,T8` `6/6`) and `soak-45m-loopback.json` checks `1_accounting` (`2,185/2,185`, `0` lost,
  `0` duplicates, `0` retries), `2_resource_plateau` (master RSS `76.4 -> 92.6 MiB <= 109.9 MiB`, workers
  bounded), `3_disk_and_journal` (Linux `--workspaces` `0700` clean, journal `1,503,065 -> 24 B` and
  `790,063 -> 24 B`), `5_clean_stop`, and `6_fault_injection` (`16/16`) ALL PASSED; only `4_probe_p99`
  failed (`baseline_p99_ms = 67.402`, `late_p99_ms = 330.897`, `ratio = 4.9093 > 1.5`). Inspection of all
  `45` `probe_summary.samples` showed zero latency degradation: clean baseline (`[270, 1350)`, `n=14`,
  `4` fault-excluded) had median `32.38 ms` (`13/14` in `30.36–37.86 ms` + one `[12]=71.816 ms`); clean
  late (`>= 1485 s`, `n=16`, `4` fault-excluded) had median `31.28 ms` (lower than baseline), last 6
  probes `24.59–28.69 ms` (`mean = 27.11 ms`, faster than early), `14/16 <= 33.45 ms`, and failed solely
  from one `369.801 ms` sample (`[28]` at `1695.77 s`) plus `[37]=110.443 ms`.
- **Problem:** `check_soak_probe_p99` and `check_p99_ratio` in `benchmarks/endurance/endurance.py` were
  unsound on shared runners for three compounding reasons:
  1. `run_soak` coupled probes to `--sample-interval 60s`, leaving only `14–16` clean probes per window
     (`min_samples_per_window = 10`), where `p99` (`0.85 * max + 0.15 * second_max`) equals the single worst
     sample (`> 6%` weight per sample).
  2. `check_p99_ratio` lacked an absolute floor (unlike `check_memory_plateau`'s `max(10%, 32 MiB)`), so a
     sub-second host glitch on a `~30–67 ms` loopback baseline triggers `1.5x`.
  3. Default `fault_pad_s = 15.0` after `end_s` can let worker reconnect / failover drain tails reach clean
     windows once probe cadence increases.
- **Do:** (Per [design 0065](design/0065-large-transfer-and-long-run-tests.md#d3-soak-scenario-endurancepy-soak) D3 #4 / #6.4):
  1. Failing check first: added `test_threshold_arithmetic` `floor_ms` assertions,
     `test_soak_probe_p99_shared_runner_hardening_test102` (including `45821686282` replay, uniform
     `~30 ms -> ~200 ms` and `~30 -> ~110 ms` regression failure checks, high-cadence outlier immunity, and
     `30 s` pad checks), and CI `--probe-interval 6s` check in `tests/test_endurance_harness.py`; before the
     initial fix `tests/test_endurance_harness.py` failed (`Ran 41 tests: FAILED (failures=1, errors=2,
     skipped=1)` — `TypeError` on `floor_ms`, `KeyError: 'reason'` at `14/16` samples, missing
     `--probe-interval 6s`), and tightening `500 ms -> 100 ms` tests before updating
     `SOAK_PROBE_P99_FLOOR_MS` failed (`Ran 41 tests: FAILED (failures=2, skipped=1)` — `200 ms` slowdown
     and `330.897 ms` `45821686282` replay accepted under `500 ms`).
  2. In `benchmarks/endurance/endurance.py` and `.github/workflows/ci.yml`: added decoupled `--probe-interval`
     (default `min(6s, --sample-interval)`, `--probe-interval 6s` in CI `endurance` job -> `~140–160` clean
     probes/window in `45m`), raised `SOAK_MIN_PROBE_SAMPLES_PER_WINDOW = 30`, added `floor_ms = 100.0` ms
     in `check_p99_ratio` / `check_soak_probe_p99` (`max(1.5x baseline, 100 ms)` tied to measured `32 ms`
     median / `+39–79 ms` runner noise while catching `30 -> 200 ms`), and widened `SOAK_PROBE_FAULT_PAD_S`
     from `15.0` to `30.0` (with `soak_fault_pad_seconds` scaling to `>= 5 s` when `fault_scale < 0.25`);
     updated `docs/design/0065-large-transfer-and-long-run-tests.md` (documenting both the `100 ms`
     noise justification and the `worker_kill`, `link_cut`, and `queue_burst`/`master_restart` post-`end_s`
     recovery tails) and `benchmarks/endurance/README.md`.
  3. Verified `tests/test_endurance_harness.py` (`41` tests: `40` ok, `1` skipped without
     `OXIDESWARM_TEST_BIN`), `tests/test_m1_challenger_hygiene.py` (`5/5 OK`),
     `f2_t2_backlog_no_duplicate_ids_and_valid_lines` (`1/1`), and a `3m` live loopback soak
     (`--duration 3m --fault-scale 0.1 --load-scale 0.1 --sample-interval 5s --probe-interval 2s --out ...`,
     debug binary under `nice -n 10`): `all_passed = True` (`6/6` checks: `1_accounting` `112/112`,
     `2_resource_plateau` `PASS`, `3_disk_and_journal` `95,042 -> 24 B`, `4_probe_p99` `88/88` ok / `9`
     fault-excluded / `baseline_count = 35` `78.15 ms` / `late_count = 31` `79.512 ms` / `ratio = 1.0174` /
     `floor_ms = 100.0` / `limit_ms = 117.225`, `5_clean_stop` `leftover_pids=[]`, `6_fault_injection`
     `1/1`).
- **Done when:** `tests/test_endurance_harness.py` (including CI run `45821686282` replay, uniform
  `30 -> 200 ms` regression failure, single-outlier high-cadence immunity, 30-sample minimum, 100 ms floor,
  30 s fault pad, and CI YAML check), `tests/test_m1_challenger_hygiene.py`, backlog hygiene tests, and a
  short loopback soak pass locally, and CI `endurance (loopback)` passes `4_probe_p99` after merge.

## Phase 3: make the documents true

The standard in `docs/README.md` requires "only what the code does". These items apply it.

## Phase 4: finish partial features


### TEST-103: CI `endurance (loopback)`: `4_probe_p99` still fails after TEST-102 on two isolated `~400 ms` probes

- **Evidence:** `master` CI `workflow_dispatch` run `45975322901` (`2026-11-27T09:37:59Z`, `a255c3c7`, which
  contains the TEST-102 fix), job `endurance (loopback)` on `ubuntu-latest` (4 cores): checks
  `1_accounting`, `2_resource_plateau`, `3_disk_and_journal`, `5_clean_stop` and `6_fault_injection` passed;
  `4_probe_p99` failed with `baseline_p99_ms = 131.578` (`n = 138`), `late_p99_ms = 296.324` (`n = 160`),
  `limit_ms = 197.367`, `ratio = 2.2521 > 1.5`. All `439` probes succeeded. The median per 5-minute bucket
  stayed between `26.7` and `28.9 ms` for the whole 45 minutes, so latency did not drift. The late p99 comes
  from two isolated samples, `419.5 ms` at `2377 s` (23 s before the worker kill at `2400 s`, which the
  30 s pad after a fault does not cover) and `386.1 ms` at `2607 s`; with `160` samples p99 is about the
  second worst sample. The baseline p99 also rests on single samples (`196.7 ms` at `760 s`, `154.2 ms` at
  `730 s`). The endurance job passed on `master` runs `45963013877` and `45988260366` with the same code.
- **Problem:** A ratio of two p99 values from about 150 samples on a shared runner is decided by the two
  worst samples of each window, so two host stalls fail the job even when the cluster is unchanged.
  TEST-102 lowered the floor from `500` to `100 ms` on purpose, so a uniform slowdown to about `200 ms`
  is caught; the fix must keep that.
- **Do:**
  1. Failing check first: replay the samples of run `45975322901` in `tests/test_endurance_harness.py`
     and show that the current check fails them.
  2. Make the check robust to a few isolated spikes while it still fails the TEST-102 slowdown cases, for
     example by comparing a lower percentile (p90 or p95) or by trimming the worst `k` samples per window,
     and by also padding the time just before a fault starts. Record the choice in design 0065 D3 #6.4.
  3. Keep `--probe-interval 6s` and the `100 ms` floor unless the design record explains a change.
- **Done when:** The replay of `45975322901` and the TEST-102 replay of `45821686282` pass, the uniform
  slowdown tests of TEST-102 still fail as they should, `python3 tests/test_endurance_harness.py` passes,
  and the job is green on two later runs on `master`.
- **Status (2026-12-13):** **Implemented** (`#500`). Verified by `agent-mac-ag` (`MA5`, `test_runs/mac_test103_loop_2026-12-13.md`): `8/8` CI `endurance (loopback)` runs green since `#500` (including two on `master`: `46850214279`, `47834122793`, plus six `release/*` Q108 runs) and `20/20` consecutive local runs of `tests/test_endurance_harness.py` PASS.


### TEST-104: Windows CI: `test_a_task_cannot_signal_or_inspect_foreign_processes` gets no output from its PowerShell task within the capped `35 s`

- **Evidence:** `master` CI `workflow_dispatch` run `46014247326` (`2026-11-27T14:15:17Z`, `a255c3c7`), job
  `workspace tests (windows-latest)`: `crates/worker/tests/test_feat3_os_isolation.rs:4675`
  (`windows::test_a_task_cannot_signal_or_inspect_foreign_processes`) failed with
  `fs: task did not start: [] (stderr: Task timed out after 35s)`; the other `30` tests of the binary passed.
  The task printed nothing, not even `TASK_STARTED`, and stderr was empty. This is the first failure of the
  job in `52` `ci.yml` runs on `master` since `2026-11-24T00:00:00Z`.
  - **2026-12-01 Windows 11 reproduction & timing study** (`RUSTY_GRID_REQUIRE_APPCONTAINER=1`, non-elevated,
    14 physical / 20 logical cores, clean trees):
    - Baseline clean `origin/master` (`abe9f283`, `git status --porcelain` empty): `50/50` passed alone
      (`wall 2.672–3.844 s`, median `3.172 s`, `0` hangs) and `50/50` passed under `4` Python CPU busy loops
      (`wall 3.203–3.984 s`, median `3.703 s`, `0` hangs).
    - Fix commit `2832f943` (branch `win/test-104-windows-isolation-timeout`, `60 -> 35 s` clamp removed in
      `win_task`/`win_cmd_task`, `[timing]` prints `to_task_started` and `total` ms): `50/50` passed alone
      (`0` hangs; `to_task_started` p50 / p95 / max: `fs` `189 / 365 / 421 ms`, `fs+net` `148 / 242 / 5696 ms`,
      `off` `113 / 223 / 1926 ms`; total task ms p50 / max: `fs` `331 / 700 ms`, `fs+net` `290 / 6000 ms`,
      `off` `249 / 2148 ms`) and `50/50` passed under `4` Python CPU busy loops (`0` hangs; `to_task_started`
      p50 / p95 / max: `fs` `217 / 267 / 276 ms`, `fs+net` `170 / 212 / 221 ms`, `off` `134 / 174 / 182 ms`;
      total task ms p50 / max: `fs` `371 / 464 ms`, `fs+net` `336 / 417 ms`, `off` `288 / 371 ms`).
    - **Cause:** Slow PowerShell cold start, not an AppContainer hang (`0` hangs across `200/200` runs / `600`
      PowerShell spawns). Even on an idle 14-core Windows 11 desktop, time to `TASK_STARTED` spiked `38×`
      (`148 -> 5696 ms`, finishing the rest of the task in `304 ms`) under `fs+net` and `17×`
      (`113 -> 1926 ms`) under `off`. On a loaded 4-vCPU `windows-latest` runner executing all `31` isolation
      tests in parallel, the silent `60 -> 35 s` clamp in `win_task`/`win_cmd_task` (added in `63828123`)
      terminated a slow PowerShell start before `TASK_STARTED` was printed.
- **Problem:** The test asks `win_task` for `60 s`, and `win_task` silently caps a request of exactly `60`
  to `35 s`. A PowerShell start inside a fresh AppContainer profile with a private desktop on a starved
  runner can take that long, so the test decides on a wall-clock window (the lesson of TEST-36 to TEST-38).
  One run cannot tell a slow start from a hang in the AppContainer or desktop set-up.
- **Do:**
  1. Reproduce on Windows 11: run the test 50 times alone and 50 times under 4 to 6 CPU busy loops, and
     record the time to `TASK_STARTED` per run.
  2. If the start is only slow, remove the special `60 -> 35` cap in `win_task` and `win_cmd_task` for
     this test (or use `WIN_WAIT_TIMEOUT`), and print the elapsed time instead of asserting a window.
  3. If a run hangs past `90 s`, it is a BUG in the Windows isolation start-up: capture the process tree and
     file it.
- **Done when:** The cause is written here, the test passes `50/50` under busy loops on Windows 11, and the
  next `20` `workspace tests (windows-latest)` jobs on `master` pass. (Steps 1–2 and `50/50` under busy loops
  done on `2026-12-01`; stays `Partial | In` pending `20` passing `workspace tests (windows-latest)` jobs on
  `master` after merge.)

### TEST-112: Rare race in `master_restart_recovery::rv158_probe_result_during_master_shutdown_is_lost_and_task_reruns` (`runs=2` in 1/12 rounds)

- **Evidence:** PR `#386` (`ba2431e8`), CI run `47822294993` attempt 1, job `workspace tests (ubuntu-latest)`
  (`146639701392`, `2026-12-07T13:04:18Z`, claimed via `agent_bridge.py claim`:
  `claims/item/TEST-112__win__20261207T132701434699Z__924c737e.json`; unrelated to `#386` and absent from the
  prior 25 failed CI runs). Exact CI log excerpt:
  ```text
  RV158 P3 round=0 delay_ms=0 runs=2 state=Completed retry=0 failover=0 evacuation=0
  RV158 P3 round=0 ran twice (task bb5d7ce7-f256-4495-9829-ce17ed48e7ca, worker 76a06ea5-6e9d-449c-9d83-a034456d48ab); marker:
  run
  run
  RV158 P3 log: 2026-12-07T13:04:08.969498Z  INFO rusty_grid_master::session: Worker successfully registered with master worker_id=76a06ea5-6e9d-449c-9d83-a034456d48ab session_id=1 remote=127.0.0.1:53634
  RV158 P3 log: 2026-12-07T13:04:08.969762Z  INFO rusty_grid_worker::client::session: Worker successfully registered with Master worker_id=76a06ea5-6e9d-449c-9d83-a034456d48ab heartbeat_interval_secs=3
  RV158 P3 log: 2026-12-07T13:04:09.038911Z DEBUG rusty_grid_worker::sandbox: Sandbox destroyed task_id=bb5d7ce7-f256-4495-9829-ce17ed48e7ca
  RV158 P3 log: 2026-12-07T13:04:09.123407Z  INFO rusty_grid_worker::client::session: Worker successfully registered with Master worker_id=76a06ea5-6e9d-449c-9d83-a034456d48ab heartbeat_interval_secs=3
  RV158 P3 log: 2026-12-07T13:04:12.265595Z  INFO rusty_grid_master::session: Worker successfully registered with master worker_id=76a06ea5-6e9d-449c-9d83-a034456d48ab session_id=1 remote=127.0.0.1:58216
  RV158 P3 log: 2026-12-07T13:04:12.265914Z  INFO rusty_grid_worker::client::session: Worker successfully registered with Master worker_id=76a06ea5-6e9d-449c-9d83-a034456d48ab heartbeat_interval_secs=3
  RV158 P3 log: 2026-12-07T13:04:12.272904Z DEBUG rusty_grid_worker::sandbox: Sandbox destroyed task_id=bb5d7ce7-f256-4495-9829-ce17ed48e7ca
  RV158 P3: rounds=12 ran_twice=1
  thread 'rv158_probe_result_during_master_shutdown_is_lost_and_task_reruns' panicked at crates/master/../../tests/master_restart_recovery.rs:1165:5:
  assertion `left == right` failed: task ran twice in 1/12 rounds (left: 1, right: 0)
  ```
- **Problem:** Root-caused (`2026-12-07`, explaining both `TEST-41` and `TEST-112`, including why both occurred
  exclusively on `round=0` and never in single-test stress loops): after `master1.shutdown()` releases
  ephemeral port `P`, `rv158` sleeps `200 ms` before calling `spawn_rebound_master(master_addr)`. During that
  `200 ms` gap on `round=0`, sibling parallel test
  `test_master_restart_recovers_completed_queued_uncharged_running_and_fails_zero_retry_running` (on another
  OS thread invisible to `rv158`'s thread-local `LogSink`) binds `127.0.0.1:0` with
  `with_session_resume_hold(Duration::ZERO)` and receives OS-reused port `P`. At `+84 ms`
  (`13:04:09.123407Z`, matching `backoff.initial = 80 ms`), `rv158`'s unauthenticated `w1` reconnects to port
  `P`, receives `RegisterAck { accepted: true, hold_secs: 0 }`, and runs
  `crates/worker/src/client/session.rs:1470` (`expire_resume_window("reconnected to a Master with
  session-resume disabled")` -> `outbox.clear()`), wiping its buffered `TaskResult`. The sibling master runs
  its `3_000 ms` `t_run_retryable` task while `rv158`'s `spawn_rebound_master` retries `EADDRINUSE` for
  `3.14 s` (`13:04:09.123Z` -> `13:04:12.265Z`); once `master2` finally binds port `P`, `w1` reconnects with
  an empty outbox and `master2` re-dispatches the task (`runs=2`, `retry=0`, `failover=0`, `evacuation=0`).
- **Do:**
  1. Reproduce with a failing-first regression test where a foreign `session_resume_hold = 0` master occupies
     `master_addr` during the shutdown-to-rebind gap (`test_112_foreign_zero_hold_master_during_restart_gap_must_not_wipe_resume_outbox`).
  2. Reserve restarting tests' ephemeral ports across shutdown-to-rebind gaps (`RebindPortGuard` + serialized
     `127.0.0.1:0` allocation across all tests in `tests/master_restart_recovery.rs`, including the child CLI
     process) and isolate in-process master/worker pairs with unique per-test/per-round `ClusterSecret`s.
- **Done when:** Both regression tests (`RebindPortGuard` port reservation and `ClusterSecret` outbox
  preservation against a foreign `hold=0` master) pass alongside `master_restart_recovery` `10/10` x2 locally
  and in CI.

### TEST-116: Q108 Run 2 `ubuntu-latest` flake in `e2e_opaque_suite::s1_local_cluster_task_and_dashboard_telemetry_e2e`

- **Evidence:** Release `0.4.9` Q108 Run 2 (`47999804543`, `2026-12-08`, `release/0.4.9-q108 @ ae9d0526`),
  `workspace tests (ubuntu-latest)` (`147272893177`): `s1_local_cluster_task_and_dashboard_telemetry_e2e`
  panicked at `crates/cli/tests/e2e_opaque_suite.rs:160` (`doctor --json` exit `1`, empty `stderr`).
- **Status (2026-12-13):** **Partial (`In`)**. PR `#670` (`5b326e72`) updated `ox_ok`/`oxj` to print both
  `stderr` and `stdout` and dump `master`/`w1`/`w2` logs on `doctor` failure so any recurrence captures the
  failing check. `s1` passed in Q108 Runs 1, 3, 4, and 5 and all subsequent `master` push runs; stays `Partial`
  until either a recurrence reveals a root cause to fix or a 20-run loop / Q103 window closes it.

### TEST-118: `tests/test_launcher_scripts.py::test_switch_role_master_flow_and_tracked_stop` ephemeral port collision

- **Evidence:** `master` push CI run `48093692064` (`c765d07e`, `2026-12-08T15:59:14Z`), job `agent bridge
  (ubuntu-latest)` (`147580233528`): `AssertionError: '0.0.0.0:50585' unexpectedly found in 'master --listen
  0.0.0.0:50585 --web-ui-addr 127.0.0.1:50585 ...'` at `tests/test_launcher_scripts.py:365`.
- **Problem:** Line `353` calls `cport, dport = free_port(), free_port()` sequentially, closing the first probe
  socket before binding the second, allowing the kernel to hand out the same ephemeral port twice.
- **Done when:** Distinct ports are allocated while holding both probe sockets open simultaneously (or a helper
  `free_ports(2)`), with a regression test and `test_launcher_scripts.py` passing x2.

### TEST-119: `test_feat5_graceful_worker_shutdown_flushes_final_checkpoint` single-shot `get_checkpoint` race

- **Evidence:** `master` push CI run `48093692064` (`c765d07e`, `2026-12-08T16:13:06Z`), job `workspace tests
  (ubuntu-latest)` (`147580233697`): failed in `170 ms` at
  `crates/worker/tests/test_feat5_process_checkpoints.rs:691:5` (`graceful shutdown must flush final OXCP1
  checkpoint to Master before Disconnecting`).
- **Problem:** Immediately after `w1_handle` resolves (`session.close(farewell)` writes `Checkpoint` and
  `Disconnecting` to the worker's TCP socket), line `691` runs a single-shot `master.get_checkpoint(&task_id).await`
  without waiting for Master's async session reader loop to commit the incoming `Checkpoint` frame.
- **Done when:** Confirm whether the race is test-side only or also worker-drain ordering, fix with a bounded
  poll (and worker fix if reproduced), and verify `test_feat5_process_checkpoints` passes 20 consecutive runs.

### BUG-55: `parse_tar_size` base-256 `checked_shl(8)` silently truncates `>= 2^64` sizes

- **Evidence:** Found during `V11` security audit (`2026-12-07`, `claims/item/BUG-55__win-2__*`): in
  `crates/cli/src/update/extract.rs`, `val.checked_shl(8)` checks only that shift amount `8 < 64` (always
  `Some`), silently discarding the top 8 bits on 12-byte GNU base-256 tar sizes `>= 2^64` (and accepting
  negative/two's-complement high-bit sizes).
- **Done when:** `parse_tar_size` rejects base-256 values exceeding `u64::MAX` and negative encodings with
  `UpdateError::Verify`, with failing-first unit tests.

### BUG-56: `scripts/agent_bridge.py send` peer freshness ignores `<peer>_activity.json`

- **Evidence:** Claimed `2026-12-07` (`claims/item/BUG-56__win-2__*`); PR `#685` open. `describe_peer_freshness`
  read only `nodes/<peer>_state.json` (watcher heartbeat), warning falsely when an agent reported fresh activity
  in `nodes/<peer>_activity.json`.
- **Done when:** `describe_peer_freshness` takes the newer `updated_at_utc` across state and activity, emits
  `[INFO]` when either is fresh, emits `[WARN]` only when neither exists or both are stale, and `#685` merges.

### BUG-57: Windows ACL revoke reads `windows_acl_grants.txt` without shared OS lock (`ERROR_LOCK_VIOLATION`)

- **Evidence:** Found during `N18` Windows verification (`2026-12-08`, `claims/item/BUG-57__win__*`); PR `#686`
  open (`[C]`). `record_acl_grant` / `record_sddl_restore` hold mandatory Windows `File::lock()` (`BUG-47`), so
  unlocked reads in `revoke_oxideswarm_toolchain_acls` and `windows/revoke-isolation-acls.ps1` fail with
  `ERROR_SHARING_VIOLATION` / `ERROR_LOCK_VIOLATION` (`code 32`/`33`).
- **Done when:** Both Rust and PowerShell revokers open `windows_acl_grants.txt` directly under shared OS locks
  (`File::lock_shared()` / `LockFileEx`), verified with concurrent lock regression tests, and `#686` merges.

### AND-1: Make the Android app build

- **Evidence:** Read. The compiler was not run, because the audit machine has no SDK platform or NDK.
- **Problem:**
  - `MainActivity.kt:317` uses `WifiManager` without an import.
  - `gradle-wrapper.jar` has no `Main-Class`, so `packaging/android/app/gradlew` cannot start.
  - No `gradlew.bat` exists.
  - No CI job or test covers the app. Nothing shows that it was ever built.
- **Do:**
  1. Add the import, and regenerate the wrapper.
  2. Add a CI job with the NDK, `build_android_jni.sh` and `./gradlew assembleDebug`.
- **Done when:** CI produces `app-debug.apk` containing `lib/arm64-v8a/liboxideworker.so`. An owner
  run on an emulator shows the worker in `oxideswarm workers`.

### AND-2: Keep the master across restarts

- **Evidence:** Read.
- **Problem:** The P2P ticket is never saved. After a reboot the app dials the literal host
  `iroh-p2p` (`BootCompletedReceiver.kt:37`). A `START_STICKY` restart has a null intent and defaults
  to `127.0.0.1:8088` (`OxideWorkerService.kt:158`). Android 9 and later block the cleartext probe in
  `MainActivity.kt:353`. `crates/android_bridge/src/lib.rs:222` assigns a new worker id on every
  start.
- **Do:** Store the ticket beside the secret. Load saved settings on a null intent. Allow cleartext
  for the probe, or drop it. Persist the worker id.
- **Done when:** With a ticket configured, a process kill and `adb reboot` both re-register under the
  same worker id.

### AND-3: Wire pre-sleep evacuation

- **Evidence:** Read.
- **Problem:** `nativeTriggerFastEvacuation` has no Kotlin declaration, and no Kotlin code listens for
  device idle. `trigger_fast_evacuation_impl` sends the permanent shutdown signal, so nothing
  reconnects after sleep. `Disconnecting` has no drain field. The test named `_under_50ms` allows
  100 ms (`tests/mobile_coordination_test.rs:901`).
- **Do:** Declare the external, and trigger it from `OxideWorkerService.kt` on a real OS signal. Make
  evacuation resumable.
- **Done when:** On an emulator, `dumpsys deviceidle force-idle` produces a `Disconnecting` frame, the
  master requeues the task, and the worker registers again after idle ends.

### AND-4: Report real worker status

- **Evidence:** Read.
- **Problem:** `onNativeLog` and `onNativeStatusUpdate` have no caller. The app reports RUNNING when
  the thread starts and shows "Connected" before any connection. In-process worker logs go nowhere.
  An unknown temperature of `-1.0` passes as a real reading.
- **Do:** Poll `nativeGetWorkerStatus` or add JVM callbacks. Install a logcat subscriber. Report
  RUNNING only after registration. Fix the sentinel.
- **Done when:** A wrong master address shows an error in the notification, and `adb logcat` shows
  worker logs.

## Phase 5: larger designs

Each item below needs a design record before code.

### CACHE-1: Reuse the result of an identical task

- **Evidence:** Read, on 2026-11-08 at `master` `fec164e`. No code in `crates/` maps a task to an
  earlier result: every submission is placed and run. Input files already have content digests
  (`BlobId` is an unkeyed BLAKE3 hash, `crates/core/src/blob.rs:55`), so a task's inputs can be
  named by hash. The Bazel Remote Execution API keys its `ActionCache` by the digest of an `Action`
  (command, input root and platform) and stores an `ActionResult`
  ([remote_execution.proto](https://github.com/bazelbuild/remote-apis/blob/main/build/bazel/remote/execution/v2/remote_execution.proto)).
- **Problem:** A coding agent that reruns `cargo test` on an unchanged tree waits for a full run.
  Workspaces (WS-1 of design 0039) make a rebuild after an edit incremental, but an exact repeat
  still runs from the start.
- **Do:**
  1. Write a design record first. It fixes the key: a BLAKE3 hash over a canonical encoding of the
     command and arguments, the environment, the working directory, the input tree digests, the
     output patterns, and the placement constraints and worker tags that can change a result
     (`os:`, `arch:`, `iso:`).
  2. Make caching opt-in per task (`submit` flag and MCP argument). A task without declared inputs
     cannot be cached, because the key cannot cover what its command reads. The design record
     states that a command which reads the network, the clock or files outside its inputs can
     return a stale result, and that this is why caching is opt-in.
  3. Store only results with exit code 0 and every declared output present. A hit returns the stored
     `TaskResult`, marked as cached, and its output blobs, without placing the task. Bound the cache
     by size with least-recently-used eviction, and pin the output blobs of each entry.
  4. Follow the wire rule for the cached marker, with a protocol version bump (FEAT-8).
  5. Record the hit rate on the WS-7 user story before MCP turns caching on by default.
- **Done when:** A test submits the same cacheable task twice: the worker runs it once, and the
  second result downloads byte-identical outputs. A change to one input file, one environment
  variable or the `os` constraint is a miss. A failed run is not stored. An entry survives a master
  restart.
- **Status (2026-12-22):** Implemented in pull request 412, released in `v0.5.0`.
  `crates/cli/tests/action_cache_e2e.rs` covers each line of "Done when". ECO-2 is the same work.

### REAPI-1: Serve the blob store as a Remote Execution API cache

- **Evidence:** Read, on 2026-11-08. REAPI v2 defines `DigestFunction` `BLAKE3 = 9`, and a server
  may implement only `Capabilities`, `ContentAddressableStorage`, `ActionCache` and
  `google.bytestream.ByteStream`, with execution disabled
  ([remote_execution.proto](https://github.com/bazelbuild/remote-apis/blob/main/build/bazel/remote/execution/v2/remote_execution.proto)).
  NativeLink has advertised BLAKE3 since
  [pull request 403](https://github.com/TraceMachina/nativelink/pull/403) (2023-11-20). A `BlobId`
  equals a REAPI BLAKE3 `Digest.hash`, and blob sizes already travel next to ids, so no rehashing
  is needed.
- **Problem:** Bazel, Buck2 and other REAPI clients cannot use the owner's machines as a remote
  cache.
- **Do:**
  1. Write a design record. It puts the gRPC listener behind the cluster secret, on a port of its
     own, behind an opt-in Cargo feature, and lists the new dependencies for the owner to approve.
  2. Implement the cache-only profile: `Capabilities` reports BLAKE3 only, CAS and `ByteStream`
     read and write the master's `BlobStore`, and `ActionCache` reads and writes the CACHE-1 store.
  3. Leave the `Execution` service out.
- **Done when:** A REAPI client set to the BLAKE3 digest function, for example Bazel with
  `--digest_function=blake3`, builds a sample project twice against the master, and the second
  build reports remote cache hits. A client without the cluster credential is refused.

## Phase 6: release

### JOIN-1: Join a machine with one token

- **Evidence:** Read, on 2026-11-08 at `master` `fec164e`. A master tells the owner to copy
  `cluster.secret` to each machine by hand, at mode 600 (`crates/cli/src/secret_cmd.rs:252`). A
  worker then also needs the master's address or a P2P ticket (`--p2p-ticket`,
  `crates/cli/src/cli_app.rs:371`). `docs/guides/two-machine-cluster.md` walks through both steps.
  Tailscale, which users compare a join against, asks only to install the client and log in on
  each device ([what is Tailscale](https://tailscale.com/docs/concepts/what-is-tailscale.md)).
- **Problem:** Joining a machine takes two values carried over two channels, and a wrong file mode
  or a stale ticket shows up only as a refused handshake.
- **Do:**
  1. Write a design record first, because this adds a CLI command.
  2. Let the master print, on explicit request only, one join token that carries the master's
     address or P2P ticket and the cluster secret. The token is as sensitive as the secret: it is
     never logged and never written to a config file.
  3. Add a join command that reads the token from standard input, so it stays out of shell history
     and process lists. It writes the secret to `~/.oxideswarm/cluster.secret` at mode 600,
     refuses to replace a different secret without an explicit flag, saves the address or ticket,
     and then runs the `doctor` checks.
  4. Add a QR code form for the Android app after AND-1.
  5. Update `README.md` and `docs/guides/two-machine-cluster.md`.
- **Done when:** A test with two temporary `HOME` directories creates a token on the master side,
  joins the worker side with it on standard input, and `doctor` passes. The written secret file has
  mode 600 on Unix. A token with one changed byte is refused. Neither stdout nor stderr of either
  process contains the secret.

### LINK-1: Show whether each link is direct or relayed

- **Evidence:** Read, on 2026-11-08 at `master` `fec164e`. The master tags each P2P worker with
  `link:Direct P2P (QUIC):<rtt>` or `link:Relay (DERP):<rtt>` (`crates/master/src/server.rs:2869`).
  `doctor` reads the tag into `WorkerSummary::link` (`crates/cli/src/doctor.rs:121`), but `render`
  (`doctor.rs:205`) never prints it, and no check warns about a relayed worker. The P2P endpoint
  uses either n0's public relays (`presets::N0`) or none (`presets::Minimal`,
  `crates/master/src/server.rs:552`). No option names a relay of the owner's own. The n0 public
  relays are rate-limited and meant for development, and a self-hosted relay needs a public IP
  address and a DNS name ([iroh hole punching](https://docs.iroh.computer/concepts/holepunching)).
- **Problem:** A worker that falls back to a relay moves blobs more slowly, and the owner cannot see
  it from `doctor`. A cluster that outgrows the public relays has nowhere else to go.
- **Do:**
  1. Print each worker's link kind and round-trip time in the `doctor` table, and add a check that
     warns when a worker is relayed.
  2. Add a `doctor` probe that moves a fixed-size blob to each worker and reports MB/s.
  3. Add a relay URL option for master, worker and client that selects a custom iroh relay. Write
     its design record and its `README.md` reference entry.
  4. Write a guide in `docs/guides/` for running a self-hosted relay.
- **Done when:** A `doctor` unit test renders the link column and a warning for a relayed worker. A
  test resolves the relay option to a custom relay map. A live run through a self-hosted relay is
  recorded with its date (steps 1 and 2 done in pull request 159; steps 3 and 4 done in
  [design 0049](design/0049-custom-relay.md) and
  [docs/guides/self-hosted-relay.md](guides/self-hosted-relay.md); pull request 548 (`b8efc301`)
  completed `oxideswarm mcp --relay-url` and config `relay_url` propagation; the live relay run is
  pending for the owner).

## Phase 6b: machines anywhere

Added on 2026-11-09 after the owner chose ecosystem model A (Q13): each person or team runs a
cluster, and trusted people add their machines to it from any network. Order: ENROLL-1 first,
then JOIN-2 and USB-1 in parallel.

### ENROLL-1: A key per machine, invites and revocation

- **Evidence:** Read, on 2026-11-09 at `master` `bd27111`. The cluster secret is the only credential
  (`crates/core/src/cluster_auth.rs`, OXS-AUTH v2). Every machine holds it, a join token carries it
  (design 0048), removing one machine means a new secret everywhere (`docs/SECURITY.md` section 5),
  and the v2 handshake has no forward secrecy.
- **Problem:** A machine of a friend or a teammate, or a machine on another network, can only join
  if the owner sends it the secret. That channel must not be chat or e-mail, and the secret cannot
  be taken back from one machine.
- **Do:** [Design 0051](design/0051-machine-identity-and-invites.md): a key per machine, OXS-AUTH v3
  (Noise `IK`) with the master's key pinned, invites that work once, expire and need approval,
  `oxideswarm invite`, `oxideswarm members`, `join` with invites and a pairing check that both sides
  confirm, roles per message, worker ids owned by their member, revocation across every connection
  lane, and `--auth secret|members|both`. Work items ENROLL-1a to 1d, in that order.
- **Done when:** `tests/cli_enroll_e2e.rs` and `tests/cli_revoke_e2e.rs` pass on Linux, macOS and
  Windows. A revoked member loses every connection, its submitted tasks are cancelled, and a task on
  its worker is requeued at once. A v2 secret worker keeps working next to a member worker. A
  machine on another network joins through `--p2p` with an invite sent by chat, and the run is
  recorded with its date.
- **Status (2026-11-21, Partial):** ENROLL-1c, first part (pull request 328): a revoked member
  loses every connection at once (worker sessions over TCP and QUIC, client connections over TCP
  and P2P, blob and MCP connections), and the tasks on its workers are requeued at once without the
  resume hold and without their checkpoints; `tests/cli_revoke_e2e.rs` passes on macOS. ENROLL-1d
  dashboard API/UI, tests, and docs are built (`crates/master/src/web_ui/members.rs`,
  `crates/master/src/dashboard.html`, `tests/dashboard_api_test.rs`, `tests/dashboard_security_test.rs`,
  `docs/reference.md`, `docs/guides/add-a-machine.md`, `docs/SECURITY.md`, `README.md`). Open:
  cancelling the member's submitted tasks (design 0051 D5 step 2, a store format change for the
  owner) and the recorded live `--p2p` invite run from another network.

### USB-1: Set up machines from a USB stick

- **Evidence:** Read. A new machine needs a binary (`README.md` Install), a credential and a
  background start (`scripts/`, `windows/`, `packaging/`), from three places.
- **Problem:** Setting up a friend's laptop or a lab PC takes several commands and some terminal
  knowledge.
- **Do:** [Design 0053](design/0053-usb-setup-kit.md): `usb create <DIR> --machines N` writes the
  release archives with `SHA256SUMS`, an invite for N machines encrypted with a passphrase, and
  installers for macOS, Windows and Linux that install for the current user, join, start at
  login and run the doctor checks. Work items USB-1a, 1b and 1c. USB-1b can start before
  ENROLL-1b against a fake `join`.
- **Done when:** `tests/cli_usb_kit_e2e.rs` and the installer launcher tests pass, and a stick made
  on one system sets up a machine of another system, recorded with its date.

### TOOL-1: Probe `python`; `--toolset` kits and a pinned private Python in the Windows USB kit

- **Evidence:** Friend trial of 2026-11-26: the Windows laptop set up from kit 0.4.5 had no Python (only the
  Microsoft Store alias `python.exe` under `WindowsApps`), no Rust and no Git, so only `cmd`, PowerShell, `tar` and
  `curl` tasks could go there and the kit gave it no workspaces. The worker probes `cargo`, `rustc` and `git` only
  (`HOST_PROBED_TOOLS`, `crates/core/src/capabilities.rs`). The owner chose the full toolset (Q99).
- **Do:** [Design 0110](design/0110-tools-on-kit-machines.md) D1 to D3, D5, D6 and the Python part of D4: stub-safe
  probes and `tool:python`; `packaging/usb/tools.lock`; `make_kit.sh --toolset`; the one install question (default
  Yes on a toolset kit, `-Tools`/`-NoTools`); Python under `<InstallRoot>\tools`, on the worker's process `PATH`
  only; the pinned end-to-end checks; `NOTICE.txt`.
- **Done when:** Test plan T1, T2 and the Python part of T3 of design 0110 pass, and `docs/reference.md` lists
  `tool:python` and the new kit options.

### TOOL-3: Private Rust GNU toolchain in the Windows USB kit

- **Do:** [Design 0110](design/0110-tools-on-kit-machines.md) D4: the four pinned `x86_64-pc-windows-gnu`
  components (the CI toolchain version) merged into `<InstallRoot>\tools\rust-<ver>`, `CARGO_HOME` in the install
  folder, `--workspaces` decided from the private `cargo`, the isolation grant recorded for uninstall, and the
  `RustCompilation` check of D5.
- **Done when:** The Rust part of T3 passes, and T5 and T6 are recorded (T6 says whether crates with C build
  scripts need a further MinGW or LLVM pack).

### TOOL-5: Private MinGW-w64 C toolchain in the Windows USB kit

- **Evidence:** 2026-11-26, worker `msi` with Rust 1.96.0 `x86_64-pc-windows-gnu` sent as a zip input: crates with
  pure Rust dependencies built, but a crate whose `build.rs` compiles C with `cc` failed with `failed to find tool
  "gcc.exe": program not found`. `rust-mingw` brings a linker only (its `GCC-WARNING.txt`). OxideSwarm depends on
  `ring`, which compiles C.
- **Do:** [Design 0110](design/0110-tools-on-kit-machines.md) D2, D4 to D6: pick the smallest MinGW-w64 GCC
  distribution that builds `ring` and the T6 crate, pin it in `tools.lock`, install it under
  `<InstallRoot>\tools\mingw-<ver>`, put its `bin` on the worker's `PATH`, add the `cc-check` crate to the kit
  checks, and name its GPL source release in `NOTICE.txt`. The same archive is the first C tool pack of TOOL-2.
- **Done when:** T6 passes on a kit machine and `cargo build --locked -p rusty_grid_cli` passes there.

### TOOL-4: Private MinGit in the Windows USB kit

- **Do:** [Design 0110](design/0110-tools-on-kit-machines.md) D4 and D6: the pinned MinGit zip under
  `<InstallRoot>\tools\git-<ver>`, `cmd\` on the worker's `PATH`, and the GPL source notice in `NOTICE.txt`.
- **Done when:** The Git part of T3 passes and `NOTICE.txt` names the exact source release.

### TOOL-2: Tool packs: portable tools delivered to workers as cached blobs

- **Do:** [Design 0110](design/0110-tools-on-kit-machines.md) D7: a task names packs (name, version, archive
  `BlobId`) in a critical `Worker` extension of design 0082; the worker unpacks each pack once into
  `<sandbox base>/cache/tools/<blake3>/`, read-only, evicted with the blob cache, and prepends it to the task's
  `PATH`; `submit --tool-pack <name>=<archive>`.
- **Done when:** A Python pack and a Rust pack run on a worker that has neither installed, with each archive sent
  once per worker.

## Phase 7: scale out

Draft, added on 2026-11-09 with Phase F of [ROADMAP.md](ROADMAP.md). The design is
[design 0050](design/0050-scale-out-architecture.md). Every item starts after the Phase D exit check
of the roadmap, and SCALE-1 comes first because it measures the limits the other items remove. The
owner's decisions Q8, Q9 and Q12 are open.

### SCALE-3: Worker-to-worker blob distribution

- **Evidence:** Read. A worker fetches input blobs from the master's `BlobStore` and uploads
  outputs to it (`crates/worker/src/blob_client.rs`, `crates/master/src/blob_store.rs`, design 0006).
  A worker's cache (`crates/worker/src/blob_cache.rs`) already verifies BLAKE3 ids.
- **Problem:** N workers that need one tree make the master send it N times, so the master's disk and
  uplink bound the grid.
- **Do:**
  1. Add a `ProtocolCapabilities` bit and a message pair so a worker advertises the blob ids it
     holds as deltas, and the master answers a missing-blob request with a short list of peers
     (design 0050 D3). Follow the wire rule and bump the protocol version.
  2. Peer fetch uses the cluster handshake and encrypted records and 4 MiB chunks, verifies the id,
     and falls back to the master when no peer answers. A worker that cannot listen (mobile,
     Windows service) stays a client only.
  3. Record the master's blob bytes with SCALE-1 before and after.
- **Done when:** A test starts N workers that need one blob: the master sends it once and the others
  fetch it from peers, and the result bytes match. A dropped peer falls back to the master.

### SCALE-4: Master high availability

- **Evidence:** Read. One `MasterServer` holds scheduling, sessions and the blob store
  (`crates/master/src/server.rs`). Design 0046 gives a journal and replay
  (`crates/master/src/store.rs`) and workers resume (`ResumeSession`), so a restart loses nothing,
  but there is no standby. `FEAT-6` refuses `ClaimMasterRole` (design 0026) and says real failover
  needs replicated state, renewed leases and a fencing epoch.
- **Problem:** The master host is a single point of failure for submission and placement.
- **Do:**
  1. Write the HA choice into design 0050 D4 after the owner answers Q9 (active-passive with a
     fencing epoch, or a Raft-replicated journal). The journal format and the epoch are fixed first.
  2. Ship the journal to a standby, add the lease and the epoch, and make every assignment carry the
     epoch so a worker refuses a lower one.
  3. Teach workers and clients a list of master addresses and dial the next on failure.
  4. Add a kill-the-leader scenario to the SCALE-1 harness.
- **Done when:** A test kills the leader with tasks queued and running: the standby takes over, no
  accepted task is lost, and no task runs more often than the at-least-once bound. A deposed leader
  places nothing after it sees a higher epoch. This item supersedes the "Design only" note of
  `FEAT-6`, which stays Implemented as the refusal.

### SCALE-5: Autoscaling providers

- **Evidence:** Read. Nothing starts or stops a worker on queue depth. `oxideswarm join` and join
  tokens exist (design 0048). Workers drain without a retry charge (`WorkerMessage::Disconnecting`,
  design 0036).
- **Problem:** The grid has only the workers someone started, so a burst waits and idle machines
  cost money.
- **Do:**
  1. Define a provider interface (`start`, `stop`, `list`) and a scaler that reads queue depth and
     free capacity per tag and respects `min`, `max` and a cooldown.
  2. Build providers in the order the owner picks (Q12). Recommended: an SSH pool, then Kubernetes,
     then one cloud. A cloud provider needs a hard `max` and a budget line.
  3. A started worker gets a scoped, short-lived join token. Scale-down drains idle workers only.
  4. Keep provider credentials in the scaler's own files at mode 600, never in `cluster.secret`.
- **Done when:** A test with a fake provider shows a backlog adding workers and idle time removing
  them within the cooldown. A live run through the first real provider on two machines is recorded
  with its date.

### SCALE-6: Multi-site federation

- **Evidence:** Read. A master knows only its own workers. Blob ids are global, so a blob moves by
  id between any two stores.
- **Problem:** A grid in one site cannot use capacity in another.
- **Do:** Only if the owner's target (Q8) needs more than one site. Design the layer in design 0050
  D8 (a metadata coordinator or peering masters), give each site its own secret and a narrow
  forward permission, and forward a task when the local site lacks a capability or capacity.
- **Done when:** A task submitted at one site runs at a worker of another, and its input blob is not
  sent twice. A site without the forward permission is refused.

### SCHED-4: Place tasks by measured worker speed and re-run stragglers

- **Evidence:** Reproduced on 2026-11-10 on a two-worker cluster over direct P2P links: a desktop
  (Intel Core i5-14600KF, 20 threads, 10 slots) and a laptop (Intel Core i7-1355U, 2 performance
  and 8 efficient cores, 12 threads, 6 slots). One PowerShell task that sums 1 to 2,000,000 takes
  about 2.3 s on the desktop and 3.5 s on the laptop when run alone. A batch of 32 such tasks with no
  worker pinned put 26 on the desktop (2.4 to 4.6 s each) and 6 on the laptop (about 51 s each), so
  the batch took 52 s; the desktop alone would have finished in about 12 s. Pinned to the laptop,
  2, 4 and 6 concurrent tasks took 2.9 s, 12.5 s and 39.6 s each (about 112 MB per task, so not
  memory). GPU work shows the same gap: a verified 8192 GEMM took 855 ms on an RTX 5060 Ti and
  11.9 s on an MX550, and 12 unpinned 4096 GEMMs went 9 and 3.
- **Problem:** `Engine::rank` (`crates/master/src/scheduler.rs`) orders candidates by load per core
  and reported CPU use; it knows nothing about how fast a worker actually runs a task. Every free
  slot is filled, so one slow or overloaded worker sets the finish time of a whole batch, and a task
  stuck on it is never moved while faster workers sit idle.
- **Do:** follow [design 0060](design/0060-speed-aware-placement.md):
  1. Record per worker an exponential moving average of the run time of each task key (task type,
     program and arguments), bounded in size, from the results the master already receives.
  2. In placement, when a worker's expected run time for the key is at least 1.5 times what a
     faster matching worker would take, counting the time until that worker frees a slot, leave the
     task queued for the faster worker. Keys with no history keep today's placement.
  3. Opt-in straggler re-run: a task the submitter marks as safe to repeat runs a second copy on an
     idle faster worker once it runs past 3 times the expected time; the first result wins and the
     other copy is cancelled.
  4. Show each worker's measured speed in `workers --json` and the dashboard.
- **Done when:** a scheduler test with one fast and one slow simulated worker shows a batch of
  identical tasks finishing at least 30 % sooner than with today's placement, unknown keys keep
  today's placement exactly (the existing scheduler tests pass unchanged), and a live two-machine
  batch like the one above finishes within 1.5 times the fast machine's own time.

## Phase 8: product and ecosystem

Draft, added on 2026-11-09 with Phase G of [ROADMAP.md](ROADMAP.md). The items start after the
Phase D exit check and run in parallel with Phase 7 where they do not depend on it. The owner's
decisions Q10 and Q11 are open. Items that overlap an existing one say which they extend.

### ECO-1: Remote Execution API compatibility

- **Evidence:** Read. REAPI-1 plans a cache-only profile: `Capabilities`, CAS, `ByteStream` and
  `ActionCache`, with the `Execution` service left out. A `BlobId` equals a REAPI BLAKE3
  `Digest.hash` (REAPI-1 evidence).
- **Problem:** Bazel, Buck2 and Pants can use the grid as a cache but cannot run actions on it.
- **Do:** After REAPI-1 and ECO-2, implement the `Execution` service: turn an `Action` into a task
  with the input root as a blob tree and the output paths as output patterns, run it under
  `--isolation`, and return an `ActionResult`. This item extends REAPI-1; it does not replace it,
  and the cache part stays REAPI-1. Order against ECO-6 follows decision Q10.
- **Done when:** A sample Bazel project with remote execution pointed at the master builds, and a
  second build hits the action cache. A client without the cluster credential is refused.

### ECO-2: Action cache

- **Evidence:** See CACHE-1. It is the same work and keeps its own section.
- **Problem:** Identical tasks run again.
- **Do:** Carry out CACHE-1 as written. ECO-2 is its name in Phase G so the exit check can reference
  it. Do not write a second design.
- **Done when:** The "Done when" of CACHE-1 passes.

### ECO-3: Multi-tenancy and quotas

- **Evidence:** Read. `AuthScope` (`crates/master/src/auth.rs`) covers the dashboard only. The
  cluster secret is one trust domain, and `Task` has no tenant or project field
  (`crates/core/src/task.rs`). `retry_history` is the only audit-like record.
- **Problem:** A shared grid cannot tell submitters apart, limit them or show who did what.
- **Do:**
  1. Add tenant and project to `Task` and a protocol feature bit (wire rule, version bump).
  2. Issue scoped tokens (a new HMAC label per purpose) so a client does not hold the secret.
  3. Add quotas per tenant: concurrent tasks, queued bytes, CPU-seconds per day, blob share.
     Admission refuses with a typed error.
  4. Add an append-only audit log of submit, cancel and read, in the journal store.
  5. Document that tenants are not mutually hostile (design 0050 D6).
- **Done when:** A second tenant over its quota is refused with the typed error, a scoped token
  cannot do what another purpose's token does, and the audit log shows the refusal.

### ECO-5: Packaging for package managers and containers

- **Evidence:** Read. REL-4 (`.github/workflows/release.yml`) builds archives and `SHA256SUMS` on
  `v*` tags, and no tag exists. `ls` of the repository root shows no container file. `packaging/`
  holds launchd, Windows service and Termux installers.
- **Problem:** Installing means downloading an archive and unpacking it by hand.
- **Do:**
  1. After the first tag, add a Homebrew formula, a winget manifest, `.deb` and `.rpm` packages and
     a container image of the master and worker. Each is built in CI from the release archives.
  2. Sign the Windows binary, and sign and notarize the macOS binary. This needs the owner's
     certificates and accounts (owner item).
  3. Never put the secret in an image or a package; the README shows how to mount it.
- **Done when:** A fresh macOS, Windows and Linux machine installs from its package manager and runs
  `oxideswarm doctor`. The macOS binary passes Gatekeeper and the Windows binary shows a publisher.

### ECO-6: Client SDKs and a versioned public API

- **Evidence:** Read. The client protocol is `ClientMessage` / `ClientResponse` with
  `protocol_version` (design 0040), and MCP exposes six tools (`crates/cli/src/mcp.rs`). Both
  change with the wire protocol, and `PROTOCOL_VERSION_MIN_COMPATIBLE` equals the current version.
- **Problem:** A program outside this repository must track the wire format to submit work.
- **Do:**
  1. Choose a public surface (an HTTP/JSON API on the dashboard listener, or a stable subset of the
     client protocol) and version it separately from the internal protocol, with a stated
     deprecation rule.
  2. Publish typed SDKs for Python and one more language (decision Q10), generated from one
     description of the API.
  3. Add a conformance test that runs each SDK against a master.
- **Done when:** The API description and the SDKs are in the repository, and each SDK passes the
  conformance test in CI against the built master. A change to the internal protocol does not fail
  it.

### ECO-7: Integrations for coding agents and CI

- **Evidence:** Read. `docs/guides/mcp-client-setup.md` covers Claude Code, Codex and Cursor over
  stdio (DOC-7). Nothing runs CI jobs on the grid.
- **Problem:** Other agents need their own setup, and a team's CI cannot use idle machines.
- **Do:**
  1. Add tested MCP setups for more common agents and a one-line check that each lists the tools.
  2. Add a GitHub Actions runner pool: a worker mode or a small adapter that registers as a
     self-hosted runner, picks jobs by label, and runs each in a fresh sandbox under `--isolation`.
     State that a workflow from a fork must not run on it without approval.
- **Done when:** A guide per agent has a recorded run. A workflow in a test repository runs on a
  grid worker and reports its result to GitHub.

### ECO-8: Documentation site and community

- **Evidence:** Read. `CONTRIBUTING.md` and the REL-5 files exist. Documents are Markdown under
  `docs/` and no site renders them.
- **Problem:** A newcomer has no single place to read, ask or report a vulnerability.
- **Do:**
  1. Build a documentation site from `docs/` in CI, with the same links check.
  2. Add a governance file (who decides, how a change is accepted), a code of conduct, a security
     reporting policy with a contact, and issue and discussion templates. The owner decides each
     (owner item, and Q11 for licence).
  3. Link all of it from `README.md`.
- **Note (2026-11-10):** LV-14 carries out step 2, except the security reporting policy, which
  REL-5 delivered.
- **Done when:** The site builds in CI and is reachable, `README.md` links the governance and the
  security policy, and a test report of a vulnerability reaches the named contact.

## Phase 9: an open compute network

Draft, added on 2026-11-10 from Phase H of [ROADMAP.md](ROADMAP.md). The architecture and the stage
exit checks are in [design 0054](design/0054-open-compute-network.md). Decisions Q15 to Q18 of the
roadmap are open; Q96 closed Q14 on 2026-11-19. Each item starts with a threat model of its own and an independent review.
[Design 0094](design/0094-road-to-a-shared-research-grid.md) (Accepted, 2026-11-19) orders these items
as stages of a shared research grid: NET-1, NET-3 and NET-4 in its Stage 2, and NET-2 and NET-5 to
NET-8 in Stage 3. The first part of NET-4 is NET-9, in Phase 19.

| ID | Do | Done when |
|---|---|---|
| NET-1 | `TaskSpec::Wasm` run by a WebAssembly runtime with memory, CPU fuel, file and network grants, and a deterministic mode | The same `.wasm` task gives byte-identical output on macOS, Windows and Linux workers |
| NET-2 | A versioned protocol between clusters to lend workers, with credit records that both sides sign | Cluster A runs a task on a worker that cluster B lends it, and both credit logs agree |
| NET-3 | k-of-n redundancy for deterministic tasks, unannounced spot checks, reputation per key | A planted cheating contributor is caught, and its results are never accepted |
| NET-4 | Opt-in per machine, CPU, hours and battery caps, metered networks off, a local stop switch, a task-class policy | A contributor's stop switch ends every task within 5 s, and caps hold under load |
| NET-5 | Throw-away VMs per task: Firecracker or Cloud Hypervisor, Virtualization.framework, Hyper-V | Attack tests cannot read host files or reach the network beyond the grant |
| NET-6 | Clusters publish capacity and task classes through gossip or a DHT over iroh | Clusters find each other with no central server |
| NET-7 | A written protocol specification, a conformance test suite, a security process and a neutral steward | Two independent implementations pass the suite together |
| NET-8 | Optional trusted execution (AMD SEV-SNP, Intel TDX, GPU confidential computing) with attestation | A task's attestation is checked before its inputs are released |

## Phase 10: lasting value

Added on 2026-11-10 from [design 0058](design/0058-lasting-value.md), at the owner's word, for its
first items. The record plans assurance, a written specification, citable evidence and stewardship,
and adds no feature. Its other items (LV-2, LV-3, LV-6 to LV-9, LV-11 to LV-13, LV-16 and
LV-17) stay in the design record until the owner adds them here. LV-4 and LV-15 are in Phase 13
since 2026-11-17. The four items below do not depend
on each other and can run in parallel. None changes the wire format, a CLI flag or a default, so
none needs a design record of its own.

### LV-5: Supply chain: dependency policy, release provenance, outside checklist

- **Evidence:** Read on 2026-11-10 at `master` `2f22c48`. CI runs `cargo audit`
  (`.github/workflows/ci.yml`, job `audit`), and Dependabot is configured. No `deny.toml` exists.
  `.github/workflows/release.yml` writes `SHA256SUMS` and attaches no signature and no provenance.
  The workflows name actions by tag (`actions/checkout@v7`, `Swatinem/rust-cache@v2`,
  `taiki-e/install-action@v2`), not by commit.
- **Problem:** A checksum proves that a download is intact. It does not prove where and from which
  commit an archive was built. A dependency with an unwanted licence or from an unexpected source
  would pass CI. A moved action tag would change what CI runs.
- **Do:**
  1. Add `deny.toml` and a CI job on Linux that runs
     `cargo deny --locked check licenses bans sources`. `cargo audit` keeps the advisories. Allow
     the licences that the current dependency tree uses, and list them for the owner in the pull
     request. Allow crates.io as the only source, plus any git source that `Cargo.lock` already
     has.
  2. Build provenance. In `release.yml`, attest every archive with `actions/attest`, in the job
     that holds the archives, with the permissions `id-token: write` and `attestations: write` on
     that job only. Add a manual `workflow_dispatch` run that builds and attests and creates no
     release, so that the step can be checked without a tag. Skip the step on pull requests from
     forks.
  3. Add the verify command to the install section of `README.md`:
     `gh attestation verify <ARCHIVE> --repo <OWNER>/<REPO>`. Say what it proves (where and from
     which commit the archive was built) and what it does not prove (that the source is safe).
  4. Pin every `uses:` in `.github/workflows/` to a full commit hash, with the tag in a comment.
     Dependabot keeps them current. Keep `permissions: contents: read` as the default of every
     workflow.
  5. Add the OpenSSF Scorecard workflow, on a schedule and on pushes to `master`, and its badge to
     `README.md`.
  6. Owner: make the `cargo deny` job a required check once it is green on `master`, and fill in
     the OpenSSF Best Practices questionnaire.
- **Done when:** The `cargo deny` job passes on `master`. A manual run of `release.yml` produces an
  attestation per archive, `gh attestation verify` accepts an archive of that run and refuses a
  copy with one changed byte, and both outputs are in the pull request. No `uses:` line in
  `.github/workflows/` names a tag or a branch. The Scorecard workflow has run once.
- **Status (2026-11-18, Partial):** Steps 1 to 5 are in pull request 342; step 6 stays with the owner.
  - Step 1: `deny.toml` allows ten licences (`Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`,
    `CDLA-Permissive-2.0`, `ISC`, `MIT`, `MPL-2.0`, `Unicode-3.0`, `Unlicense`, `Zlib`, each the only
    choice of at least one crate) plus `NCSA` for `libfuzzer-sys` only, crates.io as the only source
    (neither lock file has a git source), bans nothing and warns on duplicates. The CI job
    `cargo deny` (cargo-deny 0.20.2, not a required check) checks the workspace and `fuzz/`; both
    pass on macOS.
  - Step 2: the `checksums` job of `release.yml` attests every archive with `actions/attest`;
    `workflow_dispatch` takes `mode=attest-only` and never creates a release. Manual run
    44284015567 on `597fa14`: one attestation for 8 archives, `gh attestation verify` accepts an
    archive of that run and refuses a copy with one changed byte (HTTP 404, no attestation for the
    new digest).
  - Step 3: `README.md` (Install) has the verify command and what it proves; `docs/SECURITY.md`
    points to it.
  - Step 4: every `uses:` names a full commit with its tag in a comment; Dependabot already had the
    `github-actions` ecosystem.
  - Step 5: `.github/workflows/scorecard.yml` (weekly, pushes to `master`, SARIF to code scanning,
    results published) and its badge.
  - **2026-12-02 verification (`master`):** `Scorecard analysis` and `cargo deny` both run and pass on
    `master` (at `2996b363`: Scorecard run `46894380634`, job `143506705902`; `cargo deny` run
    `46894380689`, job `143506708720`; and at `2f480454`: Scorecard run `46813434483` and `cargo deny`
    run `46813434424`, job `143229083701`). Following `#540` (`7e4c7eef`), `cargo deny` is gated inside
    the `ci required` check; [openssf-best-practices-checklist.md](guides/openssf-best-practices-checklist.md)
    (`#547`) maps repository evidence to the Passing-level criteria for Step 6.
  - Owner (step 6): fill in the OpenSSF Best Practices questionnaire using
    [openssf-best-practices-checklist.md](guides/openssf-best-practices-checklist.md) and add the badge
    to `README.md`.

### LV-10: Citation file and a DOI per release

- **Evidence:** Reproduced on 2026-11-10 at `master` `2f22c48`. The repository root has no
  `CITATION.cff`, and `README.md` has no section on how to cite the project.
- **Problem:** A paper, a course or another project that uses OxideSwarm has nothing stable to
  cite, and a release has no identifier that outlives the repository.
- **Do:**
  1. Add `CITATION.cff` in the repository root, in format version 1.2.0, with the keys
     `cff-version`, `message`, `title`, `abstract`, `authors`, `version`, `date-released`,
     `license`, `repository-code` and `keywords`. Take `version` and the licences (`MIT`,
     `Apache-2.0`) from `[workspace.package]` in `Cargo.toml`. Use the entity "The OxideSwarm
     Authors" as the author, as `Cargo.toml` does, unless the owner gives a personal name and an
     ORCID.
  2. Add a test to `tests/test_m1_challenger_hygiene.py`, with the standard library only: the file
     has every key listed above, and its `version` equals the workspace version in `Cargo.toml`. A
     version bump without the citation file then fails CI.
  3. Add a "How to cite" section to `README.md`, above "License".
  4. Owner: switch the repository on in Zenodo, so that Zenodo archives each GitHub release and
     gives it a DOI. After the next release, add the DOI to `CITATION.cff` (`identifiers`) and to
     the "How to cite" section.
- **Done when:** The new test passes on Linux, macOS and Windows, and the repository page shows
  "Cite this repository". Step 4 is finished when the DOI of a release is in `README.md`. Until
  then the item is Partial.
- **Status (2026-11-21, Partial):** Steps 1 to 3 are complete (`CITATION.cff` at format version `1.2.0`
  matching `Cargo.toml` `0.4.4` and `MIT` / `Apache-2.0`, stdlib check in
  `tests/test_m1_challenger_hygiene.py`, and `"How to cite"` in `README.md`). Step 4 (enabling
  Zenodo archiving and adding the release DOI) stays with the owner.

### LV-14: Governance files and a licence that GitHub detects

- **Evidence:** Reproduced on 2026-11-10 at `master` `2f22c48`. The repository has no
  `CODE_OF_CONDUCT.md`, no `GOVERNANCE.md` and no `.github/FUNDING.yml`.
  `gh api repos/<OWNER>/<REPO> --jq .license.spdx_id` prints `NOASSERTION`: the root holds
  `LICENSE-MIT`, `LICENSE-APACHE` and a four-line `LICENSE` that points to both. `git shortlog -sn`
  lists one human author.
- **Problem:** A newcomer cannot tell who decides, how a change is accepted or how to become a
  maintainer. Funds ask for a governance file. Tools that read the licence from GitHub see none.
- **Do:** This item carries out step 2 of ECO-8, except the security reporting policy, which REL-5
  delivered. ECO-8 keeps the documentation site.
  1. Add `GOVERNANCE.md`. State the facts as they are: one owner decides, through design records
     and the decisions table of `docs/ROADMAP.md`; coding agents implement and review; a pull
     request merges when its required checks are green and it has a review. Say how a person
     becomes a maintainer and which rights that gives, and that a neutral steward is planned for
     the public network (decision Q17). Write nothing that is not true today.
  2. Add `CODE_OF_CONDUCT.md`. Propose the Contributor Covenant 2.1 to the owner, with the private
     reporting route of `docs/SECURITY.md` as the contact. The owner decides the text.
  3. Licence detection. Ask the owner before changing any licence file. The proposal: remove the
     pointer file `LICENSE`, keep `LICENSE-MIT` and `LICENSE-APACHE`, and update what names the
     pointer file (`.github/workflows/release.yml` copies it into the archives). Check the
     repository page after the change. If GitHub still shows no licence, restore the file and
     record the result in the status log.
  4. Add `.github/FUNDING.yml` only when the owner has a sponsorship account and names it.
  5. Link `GOVERNANCE.md` and `CODE_OF_CONDUCT.md` from `README.md` and `CONTRIBUTING.md`.
  6. Add a short section to `README.md` that says how the project is built: coding agents write
     and review the code, and the owner decides and approves. The owner approves the wording.
     Funds and journals ask for this statement.
- **Done when:** The two files and the `README.md` section exist and are linked, the links test of
  `tests/test_m1_challenger_hygiene.py` passes, and the status log records what the repository
  page shows as the licence after step 3.
- **Status (2026-12-02, Partial):** Steps 1–3, 5, and 6 are implemented (`GOVERNANCE.md`,
  `CODE_OF_CONDUCT.md`, `"How this project is built"` in `README.md`, links in
  `README.md`/`CONTRIBUTING.md`/`docs/README.md`, and root `LICENSE` pointer removed while keeping
  `LICENSE-MIT` and `LICENSE-APACHE` and updating `.github/workflows/release.yml`). Post-merge GitHub
  API verification on 2026-12-02 (`gh api repos/DuongNAD/OxideSwarm --jq .license`) reports
  `spdx_id: "Apache-2.0"` (no longer `NOASSERTION`, so root `LICENSE` stays removed while `Cargo.toml`,
  `README.md`, and `CITATION.cff` declare dual `MIT OR Apache-2.0`). Step 4 (`.github/FUNDING.yml`)
  stays owner-gated until a sponsorship account is named.

## Phase 11: findings of the audit of 2026-11-15

These items come from a read-only audit of `master` at `c2462e3` (after 0.2.0 and SCALE-2). Line
numbers refer to that commit. Evidence "Read" means the code was read and nothing was run, so
confirm each item before you fix it (rule 5). On that commit `cargo clippy --workspace
--all-targets -- -D warnings`, `cargo fmt --all -- --check` and `cargo test --workspace --lib`
(1139 passed, 0 failed) passed on an Apple Silicon Mac.

## Phase 12: 0.4.0, upgrade without stopping the cluster, and stability

The goal of 0.4.0 is that a cluster can be upgraded without stopping all of it, and that it runs
stably. The first half is [design 0076](design/0076-protocol-compatibility-and-release-train.md);
the second half is the test and CI fixes below and the endurance and fuzz items that already
exist. LLM serving across machines ([design 0067](design/0067-multi-node-llm-serving-and-admission.md)) is 0.5.0.

Order:

1. PROTO-1 and the test fixes TEST-28 to TEST-32, first.
2. PROTO-2.
3. PROTO-3: a design record first, then code.
4. PROTO-4, after PROTO-3 and an update of [design 0040](design/0040-protocol-versioning.md).
5. TEST-24, TEST-25, TEST-26 and LV-1 alongside. They are already in the Index (TEST-23 and
   TEST-27 too) and are not repeated here.

REL-6 (release `v0.3.0` at protocol 9, pull request 260) is the step before this phase.

The Windows smoke test of 0.3.0 passed 9 of 9 steps at `3ecc926`, and the macOS one passed 10 of
10 at `9acc06e`. SEC-16, TEST-32, BUG-22 and CLI-2 come from the Windows report.

### PROTO-5: Keep a skew job against the release one protocol back

- **Evidence:** Read. Review of pull request 274.
- **Problem:** The skew job compares the pull request with the newest release only. After 0.4.0 that is
  protocol 10, so the one-version window (protocol 10 accepts 9) is no longer exercised against a real
  protocol 9 binary.
- **Do:** Pin a second release (v0.3.0 while the window reaches back to 9) in the skew job, with its
  `protocol.rs` for the expected verdicts, and move the pin at each wire change. Do not build it now.
- **Done when:** Each pull request shows a table row of a real release one protocol back.
- **Status (2026-11-21, Partial):** Local implementation and tests pass (`.github/workflows/ci.yml`
  `release-skew` pins `PREVIOUS_PROTOCOL_RELEASE: v0.3.0` alongside the newest release with
  per-tag directory isolation, `scripts/release_skew.py` adds `--release-tag` for distinct summary
  tables, `tests/test_release_skew.py` tests both CLI behavior and static CI workflow invariants,
  and `CLAUDE.md` / `docs/reference.md` are updated); awaiting a live GitHub pull request CI run of
  `release skew (ubuntu-latest)` showing the `v0.3.0` table row per "Done when".

### BUG-22: Count cancelled tasks apart from failed tasks in `status --json`

- **Evidence:** Reproduced once (smoke test, finding F6). After 9 failed and 2 cancelled tasks,
  `status --json` read `failed_tasks: 11`.
- **Problem:** A cancel is not a failure, and a reader of the counts cannot tell them apart.
- **Do:** Report cancelled tasks in their own field, and keep `failed_tasks` for failed tasks.
  Check the dashboard and the MCP `status` tool for the same sum.
- **Done when:** A test with one failed and one cancelled task shows 1 and 1.
- **After 0.4.0 (2026-11-17):** a separate count needs a new field in `ClientResponse::ClusterStatus`,
  which is a wire change. Under the one-version window (design 0083) a protocol 9 client would also need
  its own encoding of that response, and design 0076 allows one wire change per release, so BUG-22 waits
  for the next wire change after 0.4.0.
- **Owner decision (2026-11-19):** no protocol bump for BUG-22 alone; it goes into the next planned wire
  change.
- **Partial (2026-11-19, draft, [design 0098](design/0098-protocol-11-train.md)):** implements the base of the shared protocol 11 train (`0.5.0` per Q101, `PROTOCOL_VERSION_CURRENT = 11`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 10`, `v0.4.5` in `wire_layout_previous.txt`): adds `cancelled_tasks: usize` to `ClientResponse::ClusterStatus` (`ClientResponse::for_peer(10)` folds it into `failed_tasks`; `LegacyV10BinaryClientResponse` / `HumanLegacyV10ClientResponse` omit it for v10 peers), separates failed vs. cancelled in `TaskQueue::cluster_buckets`, displays `cancelled_tasks` in `oxideswarm status`, `status --json`, and MCP `status`, and verifies `1` and `1` end to end in `test_status_cancelled_tasks` and `window_v10_peers`. Remains `Planned` in the Index (`Partial` in draft pull request #386) until `0.4.x` ships and follow-on protocol 11 wire pull requests (`NET-10`, `ECO-9`, `TEAM-6`, `AX-3`, `CACHE-1`) merge and release.

### BUG-34: Clean up leftover blob-cache `.part` files of a killed worker without breaking shared sandbox bases

- **Evidence:** Reproduced during the `win/test-25-remote-workers` real-binary two-worker soak E2E test on Windows (`oxideswarm 0.4.4`) when a `worker_kill` fault terminated `win-a` mid-transfer (`tmp_leftovers: {"win-a_cache_tmp": ["51645078-14b0-4d61-a207-01d634f772cf.part"]}`), failing D3 check `3_disk_and_journal` (`sandbox_ok: false`).
- **Root cause:** `BlobCache::open` (`crates/worker/src/blob_cache.rs`) only removed files in `<sandbox base>/cache/blobs/tmp/` older than `STALE_TMP_AGE` (24 hours) so a worker starting on a shared `--sandbox-base-dir` would not delete another live worker's in-flight write. Hard-killed workers never run `TempPartFile::drop`, so their `.part` files remained in `tmp/` for 24 hours across restarts.
- **Fix:** Each `BlobCache` instance now holds an exclusive advisory file lock (`File::try_lock`) on `<sandbox base>/cache/blobs/owners/<owner_uuid>.lock` and names its `temp_path()` files `<owner_uuid>.<part_uuid>.part`, unlinking and calling `unlock()` on clean `Drop`. On `BlobCache::open` and worker startup (`sweep_dead_owner_tmp` via `crates/worker/src/sandbox.rs`, without creating missing cache directories), a worker probes `owners/<owner_uuid>.lock`: if `try_lock()` succeeds (`lock_file_is_still_named`), the owner is gone so its `.part` files and orphan `.lock` are removed; if `WouldBlock`, the live writer's files stay untouched. Legacy unowned `.part` files retain the 24-hour `STALE_TMP_AGE` rule, and Windows/Unix security checks cover `owners/` against symlinks, junctions, and foreign grants.
- **Done when:** A killed writer's `.part` file is removed at the next worker startup / `BlobCache::open`, while a live writer holding its owner lock in another process keeps its `.part` file untouched, on both Windows and Unix.

### BUG-41: `doctor` C8 fails after 60 s on a relayed worker instead of reporting the slow rate

- **Evidence:** 2026-11-26, trial cluster (master 0.4.4, client 0.4.4), worker `msi` forced onto the public n0 relay
  (RTT about 2.2 s, about 0.12 MB/s measured with a 50 MB input): `FAIL C8 Blob throughput msi no result within 60s
  (last state Running); the worker may not support file transfer or the link is very slow`, while C7 already
  warned that the link is relayed. An 8 MiB fetch at that rate needs about 67 s. Details in
  [design 0110](design/0110-tools-on-kit-machines.md), status log.
- **Problem:** The per-worker C8 probe uses the doctor's fixed `probe_timeout` (60 s, `crates/cli/src/doctor.rs`,
  about line 74) whatever the link kind, so a working but slow relayed worker is reported as failed.
- **Do:** Failing check first; then, for a worker whose `link:` tag says relay, either size the probe to the
  link (a smaller payload) or report the measured rate as a warning when the task is still running and has made
  progress; keep FAIL for a worker without blob support or with no progress.
- **Done when:** A relayed worker that moves data slowly gets a WARN with its rate, and the existing C8 tests pass.
- **Update (2026-11-26, `mac/bug-41-doctor-c8-relay-warn`):**
  1. Failing check first: `doctor::tests::test_bug41_relayed_worker_c8_uses_smaller_probe_and_warns_with_rate`
     failed before the fix (`left: Pass`, `right: Warn`, sending `8 MiB` to a relayed worker).
  2. Added `THROUGHPUT_PROBE_RELAY_BYTES` (`1 MiB`) and `throughput_probe_bytes_for_worker` /
     `format_throughput_mbps` (`{:.2}` below `1.0 MB/s`) / `judge_throughput` in `crates/cli/src/doctor.rs` so
     relayed workers (`worker.relayed()`) fetch a `1 MiB` probe and report `Outcome::Warn` with their measured
     rate (`!report.failed()`), while timeouts, refusals, and non-zero exits stay `Outcome::Fail` and direct/TCP
     workers keep the `8 MiB` `Outcome::Pass` probe; updated `docs/design/0001-two-node-readiness.md` and
     `docs/reference.md`.
  3. Verified `doctor::tests` (`11/11`), `cli_doctor_e2e` (`7/7`), `f2_t2_backlog_no_duplicate_ids_and_valid_lines`
     (`1/1`), `tests/test_m1_challenger_hygiene.py` (`5/5`), `fmt`, workspace `clippy` (`0` warnings), and
     `ox-mode test size`.

### BUG-40: A worker that has only a P2P ticket falls back to TCP `127.0.0.1:8088` when the P2P dial fails

- **Evidence:** Owner's friend trial, 2026-11-26 04:43 UTC: USB kit 0.4.5 on a Windows 11 laptop (`msi`), worker
  started from the kit with the P2P ticket of `join` (`[worker] p2p_ticket`), no `--master`; trial master 0.4.4 on a
  Mac that had just woken from sleep (its network was down until about 04:45:50). The worker log shows
  `P2P connect 'p2p_connect' timed out after 10s master=127.0.0.1:8088`, then
  `P2P connect failed; falling back to the Master's TCP address ... master=127.0.0.1:8088` and
  `connection refused (os error 10061)` against its own loopback, twice, before the installer gave up after 30 s.
  After the Mac was back on the network the same worker registered over the relay and then direct P2P (no change
  on the laptop).
- **Problem (Read, `origin/master` `df06768d`):** `resolve_worker_target_from`
  (`crates/cli/src/cli_app/worker.rs`, about line 28) returns `DEFAULT_MASTER_ADDR` (`127.0.0.1:8088`) as
  `master_addr` when no `--master`, `RUSTY_GRID_MASTER` or `[worker].master` is set, also when a ticket is set (the
  unit test near line 779 asserts exactly that). `WorkerClient::has_tcp_fallback`
  (`crates/worker/src/client/session.rs`, about line 439) is true for any non-empty `master_addr`, so
  `establish_stream` falls back to TCP on the default loopback address after every failed P2P dial. On a machine
  that joined a remote cluster by ticket this fallback can never reach the master: it spends an attempt per
  backoff step, prints a misleading address (users and the kit's failure screen read "master=127.0.0.1:8088" as
  the cause), and would dial whatever else listens on local port 8088. The fallback was meant for a TCP address
  the user gave next to the ticket (the Android app passes both).
- **Do:**
  1. Failing check first: a unit test that a worker resolved from a ticket alone has no TCP fallback (and a log
     line of a failed P2P dial names the ticket's node id, not `127.0.0.1:8088`).
  2. Keep the fallback only for an address that was given (`--master`, `RUSTY_GRID_MASTER`, `[worker].master`):
     for example resolve `master_addr` to an empty string, or carry a `tcp_fallback: Option<String>`, when the
     address comes from the default and a ticket is set. Keep the Android path (ticket and address both given)
     unchanged. No wire change.
  3. Update the `master=` field of the P2P log lines so they name the P2P target, and `docs/reference.md` if the
     documented fallback rule changes.
- **Done when:** a worker started with only a ticket never dials `127.0.0.1:8088`, its P2P failure lines name the
  ticket target, the Android-style ticket-plus-address fallback still works (existing tests), and the change is in
  a 0.4.x patch.
- **Fix (`win/bug-40-ticket-only-no-tcp-fallback`):**
  - `crates/cli/src/cli_app/worker.rs`: `resolve_worker_target_from` now resolves `p2p_ticket` first and sets `master_addr` to `""` (instead of `DEFAULT_MASTER_ADDR`) when a ticket is configured without an explicit `--master`, `RUSTY_GRID_MASTER_ADDR` / `RUSTY_GRID_MASTER`, or `[worker].master`, while preserving explicit master+ticket fallback (including Android's `start_worker_impl`) and ticketless `DEFAULT_MASTER_ADDR`. `run_worker` also passes `iroh://<node_id>` (via `peer_announce_target`) to `announce_peer_secret` instead of `""` (`"auto"`).
  - `crates/worker/src/client/session.rs`: `establish_p2p_with_ticket` and `establish_stream` now log `master=iroh://<node_id>` on P2P dial attempts, stale-ticket errors, `no TCP fallback address configured` warnings, and explicit TCP fallback warnings (`tcp_fallback=<addr>`).
  - `docs/reference.md`: documented the ticket-only no-TCP-fallback rule under `oxideswarm worker`.
  - Failing-first tests added in `crates/cli/src/cli_app/worker.rs` (`bug40_ticket_only_has_no_tcp_fallback_while_explicit_master_keeps_it`) and `crates/worker/src/client/tests.rs` (`test_bug40_ticket_only_has_no_tcp_fallback_and_logs_node_id`, `test_bug40_ticket_plus_explicit_address_falls_back_to_tcp_and_logs_p2p_target`). Verified on Windows 11 (`origin/master` `b253f601`, `cargo +1.96.0 --locked`).

## Phase 13: the path to finished

Added on 2026-11-17 from [design 0088](design/0088-evaluation-of-2026-11-17-and-what-finished-means.md),
after the owner accepted Q82. That record states ten exit checks that together mean "finished" for
the purpose of Q1. This phase holds the items those checks need that had no row in the Index. Nine
of them have their full text in designs 0056, 0058 and 0059; the item here names the files as they
are at `master` `16b2a38` and the check. Three are new: CI-1, MAINT-2 and DOC-11.

A row in the Index starts no item:

- ADOPT-1 is the owner's (Q37). AX-1 starts after its first round, and so do ADOPT-3 and ADOPT-4, as
  Q38 recommends. Q36, Q38 and Q55 stay open.
- AX-1 to AX-3 may start before release `0.5.0` ships (Q83).

Order:

1. CI-1, DOC-11 and ADOPT-1, beside the test items of Phase 12.
2. ADOPT-2, LV-4 and MAINT-2. None of them waits for the study.
3. AX-1, then AX-2, AX-3, ADOPT-3 and ADOPT-4.
4. LV-15, after LV-5.

Every "Evidence" below was read on 2026-11-17 at `master` `16b2a38`, unless it says otherwise.

### ADOPT-1: A study of first use, in two rounds

- **Evidence:** [Design 0059](design/0059-first-users.md), D4. The owner decided on 2026-11-11 to
  run the first round with three to five people (Q37). The section "Study records" of that record
  says "None yet". The repository has 6 stars and 0 forks, and no issue has been filed.
- **Problem:** No person outside the project has installed the grid under observation. The order
  of AX-1, ADOPT-3 and ADOPT-4 rests on reasoning about users. Exit checks E8 and E10 of design
  0088 both start from this study, so it is the longest wait on the path.
- **Do:** Owner. Follow D4 of design 0059 as written:
  1. Ask 10 to 20 people the screening question, with no install, and record the answers as
     counts per kind of job.
  2. Run three to five sessions with people who named a job, on a cluster made for the study with
     its own secret. Record per session the two operating systems, the minutes to the end of each
     step, every point where the person stopped, and the job they chose.
  3. After 14 days, ask each person whether they ran a task of their own again.
  4. Write the dated table under "Study records" in design 0059. It holds no name, host name,
     address, secret or ticket.
  5. Apply the table "How the result changes the order" of D4, and record the outcome in the
     status log here.
  6. Run the second round after ADOPT-2, AX-1, AX-2, ADOPT-3 and ADOPT-4, with at least two
     people the owner has not helped before.
- **Done when:** "Study records" holds at least three sessions of the first round with measures
  M15 to M17. The item is Partial from then until the second round is recorded.
- **Status (2026-11-19, Planned):** study kit ready (PR 393): `docs/study/2026-11-adopt-1/` (English and Vietnamese participant guide, facilitator sheet, consent template, and round-one record procedure), `scripts/study_timer.py` (`P1`–`P5` labels only, standard library), and `tests/test_study_timer.py` (wired into CI `agent-bridge`); no session has run yet and nothing in the kit is a result.

### ADOPT-4: Guides for common jobs, each with a recorded run

- **Evidence:** [Design 0059](design/0059-first-users.md), D7. `docs/guides/` has one guide for a
  job a user brings (`offload-cargo-test.md`) and one for GPU command tasks (`gpu-workloads.md`).
  `HOST_PROBED_TOOLS` in `crates/core/src/capabilities.rs` probes `cargo`, `rustc` and `git` only.
- **Problem:** A user with a job other than `cargo test` has no worked example to copy.
- **Do:** As D7 of design 0059. The first round of ADOPT-1 chooses among its candidates. Each
  guide follows the guide template of `docs/README.md`, uses tools the machine's owner installed,
  shows no `--insecure`, uses `--isolation fs` where the system supports it, and names the
  release of its last recorded run. The item may add a tool to `HOST_PROBED_TOOLS`.
- **Done when:** Three guides each have a "Verify" block and a dated run record that names its
  machines and release, and the index of `docs/README.md` lists them.

### AX-2: Sharded runs, with a build-once mode for Rust

- **Evidence:** [Design 0056](design/0056-frontier-program.md), D2, part A2, and spike R2. The
  CLI has no `shard` command, and no task gets `OX_SHARD_INDEX` or `OX_SHARD_TOTAL`. Spike R2
  (how much wall time sharding saves on this repository's suite) has no record.
- **Problem:** A slow test suite runs on one worker however many machines are idle.
- **Do:** Run spike R2 first, with today's `submit`. The stop rule of design 0056 applies: if
  sharding this repository's suite over three workers saves less than 30 % of the wall time,
  AX-2 ships as a recipe in a guide only, without the build-once mode. Otherwise build part A2:
  `oxideswarm shard --count <n> -- <command>`, the two environment variables, a guide with the
  recipe per test runner, and the build-once mode with `cargo nextest archive`.
- **Done when:** R2 has a dated record. Measure M1 of design 0056 is recorded for this repository
  on three workers with its script in `benchmarks/grid/`, or the status log states that the stop
  rule applied and the guide holds the recipe.
- **Partial (2026-11-22, design 0103, prod/backlog-completion-wave3):** Implemented client-side sharded
  runs and Rust `--build-once` across `crates/cli/src/shard.rs`, `cli_app/shard.rs`, `cli_app.rs`,
  `mcp/shard.rs`, and `mcp.rs` (plus `docs/guides/sharded-runs.md` and `docs/reference.md`) with zero
  wire or store changes on Protocol 10 / Store v4: `oxideswarm shard --count <N>` (`1..=256`, capped
  at `32` concurrent handshakes) and MCP `shard` tool, `ListWorkers` pre-flight fast-fail,
  `slots:`-weighted Smooth Weighted Round-Robin worker spreading, 1-based `OX_SHARD_INDEX` /
  `OX_SHARD_TOTAL` env injection (overriding colliding `--env`), `--fail-fast` sibling cancellation,
  symlink-safe `<output_dir>/<shard_slug>/` isolation (`ensure_non_symlink_cell_dir`), pure-`std`
  `--junit-out` XML merging, and `--build-once` (one `cargo nextest archive` builder per distinct
  `(os, arch)` producing an output `BlobFile` passed into shard `Task::inputs` via `--archive-file`
  and `--workspace-remap .`, never `Task::workspace`), plus recipes for `cargo nextest`, `pytest`,
  `jest`, and `go test` in `docs/guides/sharded-runs.md` and `benchmarks/grid/bench_shard_r2_m1.py`
  (`test_bench_shard.py` `6/6`). Verified by unit tests (`11/11`), `crates/cli/tests/test_ax2_shard.rs`
  (`8/8`, using a `/bin/sh` stub `cargo` for `--build-once`), `mcp_server_e2e` (`9/9`), and the dated
  single-host loopback benchmark `benchmarks/grid/results/2026-11-22-r2-m1-macos-arm64-apple-m5.json`
  (Apple M5, 10 host CPU cores, `725` unit tests across `1..=3` local workers on `127.0.0.1` — NOT
  3 physical machines: Spike R2 achieved `51.26 %` savings `56.05 s -> 27.32 s`, clearing the `>= 30 %`
  stop rule; Measure M1 achieved `27.76 s` median / `25.54 s` min vs `54.85 s` 1-worker median,
  `0.5061x` median with `"target_met": false` against `<= 0.50x` under shared-CPU contention).
- **Progress (2026-11-24, 3-worker live record at `720106d8`):** Extended `benchmarks/grid/bench_shard_r2_m1.py`
  with `--master`/`--secret-file`/`--workers`/`--baseline-worker`/`--shard-counts` multi-machine support
  (`test_bench_shard.py` `7/7`) and recorded `benchmarks/grid/results/2026-11-24-r2-m1-3workers-macos-windows-linux.json`
  over LAN TCP across three workers (`mac-lab-worker` macOS `aarch64` `10` cores/`9` slots, `win-case-lab`
  Windows `x86_64` `20` cores/`19` slots `--isolation off`, and `linux-docker-lab` Linux `aarch64` `rust:1.96`
  Docker container on the Mac with `--init` and non-root UID `1000`, `10` container cores/`9` slots):
  - **Spike R2 (`submit`, `--count` = `1` vs `3` across all `3` workers, warm shared temp targets):**
    `1`-worker Mac median `136.036 s` (`135.19–138.64 s`, `1391` tests) vs `3`-worker parallel median
    `99.055 s` (`97.31–99.95 s`, `1347`–`1391` listed tests across OSes) = **`27.18 %` wall-time savings**,
    triggering the **design 0056 `< 30 %` stop rule** (`stop_rule_triggered: true`). Even with warm
    shared `CARGO_TARGET_DIR`, per-task workspace sync and incremental `cargo test --no-run` metadata/check
    overhead (`~48.5–53.2 s` per worker under shared-Mac CPU contention) dominates sharded execution
    (`17.7–46.4 s`), capping full-workspace `cargo test --workspace --lib` speedup below `30 %`.
  - **Measure M1 (`oxideswarm shard`, `3` runs each, `1`w Mac vs `--count 3` and `--count 6`):**
    `1`w median `137.492 s` (`134.50–138.75 s`); `--count 3` (`machines_median = 3`, SWRR `1 Mac + 1 Win + 1 Linux`)
    median `89.355 s` (`88.06–89.39 s`, **`0.6499x`**, `target <= 0.50x`: `false`); `--count 6`
    (`machines_median = 3`, SWRR `3 Win + 2 Linux + 1 Mac`) median `81.503 s` (`81.20–84.39 s`,
    **`0.5928x`**, `target <= 0.50x`: `false`).
  Stays `Partial | In` pending: (1) a 3rd physical Linux host (here Linux ran inside Docker on the Mac,
  sharing the Mac's M5 cores with `mac-lab-worker`) and evaluation of the design 0056 `< 30 %` stop rule
  (`guide recipe only` vs `--build-once` prebuilt binaries), and (2) live `--build-once` verification with a
  real `cargo-nextest` binary (absent on all three lab hosts).
- **Implemented (2026-12-05, PRs #584 and #590, design 0103 D9):** Merged native Cargo `--build-once`
  workspace compilation and shard distribution (`crates/cli/src/cargo_build_once.rs`, `shard/junit.rs`,
  `mcp/shard.rs`, `test_ax2_cargo_build_once.rs`, no `cargo-nextest` dependency required) in `#584` and
  recorded a live Apple M5 `oxideswarm shard --build-once` workspace guide in `#590`
  (`docs/guides/rust-workspace-build-once.md`).

### AX-3: Live output, `logs`, and MCP tasks

- **Evidence:** [Design 0056](design/0056-frontier-program.md), D2, part A3. A client sees the
  output of a task only in its final result. `MCP_PROTOCOL_VERSION` in `crates/cli/src/mcp.rs` is
  `2024-11-05`. The CLI has no `--follow` flag and no `logs` command.
- **Problem:** An agent waits for a long build to end before it learns that the first test
  failed, and it cannot cancel early on what it sees.
- **Do:** A design record first, because this is a wire change: new message variants (in the
  public enum, both mirror enums and all four `From` impls), a `ProtocolCapabilities` bit and a
  protocol version bump, so the release-train rule of design 0076 applies. Q55 is open and
  decides whether a long-running MCP call works without the tasks extension. Then build part A3:
  output chunks from the worker while a task runs (`crates/worker/src/runner.rs`), a bounded
  buffer per task on the master (`crates/master/src/session.rs`), `submit --wait --follow`,
  `oxideswarm logs <task>`, and an MCP server that speaks `2026-07-28` with the tasks extension
  and keeps answering `2024-11-05` clients.
- **Done when:** A client sees the first output line while the task runs. An MCP client polls a
  running task and reads an output tail. The `2024-11-05` test in `mcp_server_e2e` still passes,
  and the `release skew` job passes against the previous release.
- **Status (2026-12-22):** Implemented in pull requests 691 (AX-3a) and 516 (AX-3b), released in
  `v0.5.0`. `tests/ax3_live_output_e2e.rs` covers the first output line and the MCP tail of a running
  task, `mcp_server_e2e` passes with `2024-11-05`, and `release skew` passed on pull request 516.

### TEAM-1 to TEAM-7: One project, several coding agents and machines

- **Evidence:** This project's own process since 2026-11: agents reported work as verified when it was not,
  parallel agents edited the same files (`docs/BACKLOG.md`, `CHANGELOG.md`, test files), day queues on the Drive
  hub and this backlog are too long to load into an agent's context each time, and a failing test was retried by
  an agent many times before a person saw it. The grid can verify on several systems (AX-1, AX-2, workspaces) but
  has no notion of who works on what.
- **Do:** [Design 0111](design/0111-team-plan-leases-and-verify-gate.md): TEAM-1 the shared plan
  `.oxideswarm/plan.toml`, `plan check` and the snapshot of at most 30 lines (`plan status`, MCP `plan_snapshot`);
  TEAM-2 claims and path leases as refs `refs/oxideswarm/lease/<task>` (create-only push, fast-forward renew,
  takeover after expiry), worktrees and `plan check-diff`; TEAM-3 the verify gate (`verify`, at most 4 KB of
  failures, worker, link and toolchain per cell); TEAM-4 the circuit breaker; TEAM-5 the pull request table,
  re-verify on the latest base, and this project's first wave run on the plan (no wire change); TEAM-6 a mailbox in
  the master for events, notes and files with a long-poll wait (protocol 11), and TEAM-7 wake-ups for idle agents
  and a grid backend for `agent_bridge.py`, replacing the Drive hub.
- **Done when:** Test plan T1 to T5 of design 0111 pass or are recorded, T4 with zero file conflicts.
- **Status (2026-12-03):** TEAM-1 (#475), TEAM-2 (#480), TEAM-3 (#482), TEAM-4 (#484), and TEAM-5 (#483, #485 open) Implemented ([design 0111](design/0111-team-plan-leases-and-verify-gate.md)).

### BUG-36: `shard` and `submit --matrix` give the whole run one deadline equal to the task timeout

- **Evidence:** `crates/cli/src/shard.rs` (`execute_shards`, `run_single_task_wait`) and `crates/cli/src/matrix.rs`
  compute one `safe_deadline(timeout)` when the run starts, from `--timeout-secs` (`DEFAULT_SHARD_TIMEOUT_SECS` is
  60 for `shard`, 60 for `submit` without a workspace), and use it for every shard or cell: the handshake
  semaphore, the queue and the run. The worker enforces the same number per task. The MCP `submit` tool already
  takes a separate `wait_secs` (`crates/cli/src/mcp.rs`).
- **Problem:** `--timeout-secs` reads as the limit of each task, but the client gives up on the whole run after
  that time, queue time included. A run with more shards than free slots, or a default 60 s `cargo nextest`
  shard (design 0103 `--build-once`), reports `timed_out` for shards that would have finished in time.
- **Do:** Decide in an amendment to designs 0101 and 0103 (with `docs/reference.md`): a wait per shard that
  starts when the shard's task starts running, or a separate budget for the whole run (`--wait-secs`, as MCP
  has) with a documented default, and a larger default timeout for `shard`. No wire change. First a test that
  fails without the change: more shards than slots, each well inside `--timeout-secs`, the run longer than it.
- **Done when:** A run whose every task finishes inside `--timeout-secs` never reports `timed_out` because of
  queue time, and that test passes.
- **Status (2026-12-04):** Implemented in pull request 486 (merged in `v0.4.7`): a separate whole-run `--wait-secs` budget, default `max(1, tasks) * max(1, timeout_secs) + 5` s, and a `shard` default timeout of 300 s instead of 60 s.

### BUG-37: `doctor` C5 GPU probe stays `Queued` when macOS `sysinfo 0.30.13` under-reports available RAM (`ram_mb: 1024` vs `submit` `0`)

- **Evidence:** On 2026-11-24 21:45 UTC, `oxideswarm doctor` of release `0.4.3` reported
  `FAIL C5 GPU probe ... no result within 60s (last state Queued)` twice in a row against a `0.4.4`
  Apple M5 `--isolation fs` GPU worker and `0.4.3` master, while
  `submit --worker <w> --type gpu --gpu --matrix-dim 2048 --wait` gave `VERIFIED_OK` and `0.4.4 doctor`
  later passed C5. Claimed via `claims/item/BUG-37__mac-ag__20261124T220733857026Z__aaad783f.json`.
  Inspection of `v0.4.3` (`1c664273`) vs `v0.4.4` (`e7aca4c7`) shows zero code diff in
  `crates/cli/src/doctor.rs`, `crates/master/src/`, `Cargo.lock` `sysinfo 0.30.13`, or non-test
  `crates/core/src/{task,placement,capabilities,protocol}.rs`; `TaskView::required_features` is
  `ProtocolCapabilities::empty()` for C3, C4, C5, and `submit --gpu`, and `Placement` sets only `worker`.
  Loopback tests with SHA-256-verified `v0.4.3` and `v0.4.4` `aarch64-apple-darwin` release archives on
  Apple M5 (`32,768 MiB` RAM) passed C5 in `4–14 ms` across `0.4.3-cpu/gpu` and `0.4.4-cpu/gpu`
  (Scenario A `0.4.3-gpu` master, Scenario B1 `0.4.3-cpu` master, Scenario B2 `0.4.4-cpu --simulate-gpu`
  worker `41 ms`; `submit --matrix-dim 2048 --wait` `127 ms`, `VERIFIED_OK`), but `/api/workers` in
  Scenario B1 revealed `"ram_available_mb": 2130` out of `32768` (`vm_stat` `547,571` compressor pages,
  `memory_pressure` `61%` system-wide free). In `sysinfo 0.30.13` (`src/unix/apple/system.rs`), macOS
  `available_memory()` computes `(free + inactive + purgeable - compressor_page_count) * page_size`,
  so compressed RAM drags reported `ram_available_mb` into `~0–2 GiB` (already fixed on `master` in PR `#439`
  `8570000f` via `sysinfo 0.38.4`). Meanwhile `doctor::probe_task` assigns C3/C4 `TaskRequirements::generic`
  (`ram_mb: 512`) and C5 `TaskRequirements::gpu` (`ram_mb: 1024`), whereas `SubmitArgs::ram_mb` defaults to
  `0`. Whenever `sysinfo 0.30.13` reports `512..=1023 MiB` available (or `unstarted_ram_mb` drops headroom
  `< 1024`), `scheduler.rs::is_seat_ram_short` allows C3/C4 (`512`) and `submit` (`0`, bypassed) while keeping
  C5 (`1024`) `Queued` (`TaskStatusInfo` hides `ScheduleSkipReason`). (Note: `heavy: true` mobile thermal
  gates also distinguish C5 from C3/C4, though they apply equally to `submit --type gpu` unless cleared.)
- **Problem:** A `512x512` diagnostic GPU probe (~3 MiB) demands `ram_mb: 1024`, unlike `submit --type gpu`
  (`0`), causing C5 to stall in `Queued` whenever a `0.4.3`/`0.4.4` macOS worker's compressed memory pushes
  `sysinfo 0.30.13`'s `ram_available_mb` below `1024 MiB`.
- **Do:** Set `ram_mb = 0` on lightweight `oxideswarm doctor` probe tasks (`probe_task`, `throughput_task`,
  and `spread_check`) to match `submit`'s default, mention available RAM in C3–C5 timeout hints, and add
  regression tests in `doctor.rs` (`test_bug37_doctor_probes_use_zero_ram_floor_like_submit`,
  failing-first at `512`) and `scheduler.rs` (`test_bug37_old_doctor_c5_ram_1024_queued_under_low_ram_while_c3_c4_and_submit_run`).
- **Done when:** Both regression tests, `doctor::tests`, `fmt`, and single-crate `clippy` pass; the PR records
  the `v0.4.3`/`v0.4.4` verification and `sysinfo 0.30.13` root cause.
- **Status (2026-11-24):** Implemented (`mac/bug-37-doctor-c5-gpu-queued`).

### BUG-38: Windows USB kit 0.4.4: `Update OxideSwarm.cmd` fails replacing locked `oxideswarm.exe` and `uninstall.ps1` drops `$InstallRoot` in prompt

- **Status (2026-11-24):** Implemented (win/bug-38-usb-kit-windows). Fixed `${InstallRoot}?` interpolation in `packaging/usb/uninstall.ps1:140` and added bounded worker-exit polling plus `Copy-Item` retry on transient sharing/user-mapped-section locks in `packaging/usb/install.ps1` (`OXIDESWARM_USB_STOP_WAIT_MS` / `OXIDESWARM_USB_COPY_WAIT_MS`), with static and live Windows regression tests in `tests/test_launcher_scripts.py`.
- **Live verification (2026-11-25):** Verified `origin/master` (`d88083f2`) kit scripts over a running `v0.4.4` (`e7aca4c7`) USB-kit worker (`-Slots 1`, CPU, throwaway loopback master) in ConPTY (Drive `test_runs/win_bug38_live_2026-11-25.md`): `3/3` consecutive `Update OxideSwarm.cmd` runs passed (`Updated. Worker ... runs rusty-grid 0.4.4`, `0` lock errors, `doctor` `8/8` non-GPU checks after each), `Uninstall OxideSwarm.cmd` printed the full install path before `? [y/N]`, and post-uninstall left zero processes, folder, ACL grants, or HKCU pointer entries.

- **Evidence:** Live Windows 11 Pro x86_64 check of the released `v0.4.4` USB kit (`packaging/usb/install.ps1:931-955`,
  `packaging/usb/uninstall.ps1:140`; both byte-identical on `origin/master` `77553214`) against a throwaway loopback
  `v0.4.4` master (`127.0.0.1:19500`, `OXIDESWARM_USB_POINTER_KEY` isolated; recorded in Hub
  `test_runs/win_usb_kit_044_2026-11-25.md`).
  - Fresh `Install OxideSwarm.cmd -Slots 1`, `doctor` (`8 passed, 0 warnings, 0 failed, 1 skipped` on `C5`),
    `submit --wait --command cmd -- /c ver` (`Exit Code: 0`, `13 ms`), and `Uninstall OxideSwarm.cmd` all pass.
  - `Update OxideSwarm.cmd` (`install.ps1 -Update`) failed 2/2 times with `rc=1`:
    1. `ERROR: failed while unpacking oxideswarm-0.4.4-x86_64-pc-windows-msvc.zip: The requested operation cannot be performed on a file with a user-mapped section open.`
    2. `stopping the worker started earlier (PID 29324)` -> `ERROR: failed while unpacking oxideswarm-0.4.4-x86_64-pc-windows-msvc.zip: The process cannot access the file '%LOCALAPPDATA%\OxideSwarm-USB\bin\oxideswarm.exe' because it is being used by another process.`
  - `Uninstall OxideSwarm.cmd` (`packaging/usb/uninstall.ps1:140`) printed `"Remove the OxideSwarm install in  [y/N]:"`
    with the install path omitted.
- **Problem:**
  1. `packaging/usb/install.ps1:931-955` calls `Stop-Process -Id ([int]$old) -Force` + a fixed `Start-Sleep -Seconds 2`,
     deletes `run\worker.pid`, and immediately runs a single-shot `Copy-Item $f (Join-Path $Bin $b) -Force`. On Windows
     before the exited worker's memory-mapped executable section closes (or transient lock clears), `Copy-Item` throws
     and aborts `-Update` without restarting the worker (`doctor` fails with `0 connected`).
  2. `packaging/usb/uninstall.ps1:140` writes `"Remove the OxideSwarm install in $InstallRoot? [y/N]"`. Because `?` is
     a valid identifier character in PowerShell, `"$InstallRoot?"` resolves to unset `$InstallRoot?` (`$null`), hiding the
     target folder path from the confirmation prompt.
- **Do:**
  1. Wait for stopped worker PIDs to exit (polling `Get-Process` up to ~10 s, matching `uninstall.ps1:174-179`) and
     retry/stage binary replacement in `packaging/usb/install.ps1` with a short backoff when Windows reports a transient
     sharing/user-mapped section lock on `oxideswarm.exe` / `rusty-grid.exe` / `ox-mode.exe` (and on failure avoid
     leaving a silently dead worker or document the retry cleanly).
  2. Fix `packaging/usb/uninstall.ps1:140` to `${InstallRoot}?`.
  3. Add unit/regression coverage in `tests/test_launcher_scripts.py` verifying `$InstallRoot` renders before `?` in
     the uninstall prompt and verifying update wait/retry behavior on Windows.
- **Done when:** `Update OxideSwarm.cmd` succeeds repeatedly against an active Windows worker, `Uninstall OxideSwarm.cmd`
  prints the full install folder before `? [y/N]`, and the launcher test suite passes on Windows (`install.ps1` /
  `uninstall.ps1`).

### BUG-39: Windows: printed `icacls /remove:g` remedy exits `1332` (`ERROR_NONE_MAPPED`) when DACL contains an unresolvable SID

- **Status (2026-11-25):** Implemented (`win/bug-39-icacls-remedy`, pull request `461`).
  - **Failing-first reproduction:** Added `private_file::windows_tests::icacls_printed_remedy_handles_inherited_and_explicit_unresolvable_sids` in `crates/core/src/private_file.rs`; before the fix, an inherited synthetic unresolvable SID (`S-1-5-21-111111111-222222222-333333333-88888`) caused the printed `icacls ... /remove:g` command to fail with `Successfully processed 0 files; Failed processing 0 files` (exit `1332` `ERROR_NONE_MAPPED`).
  - **Chosen remedies and rationale:**
    1. **Private files & directories (`crates/core/src/private_file.rs`, `crates/worker/src/sandbox.rs`, `crates/master/src/members.rs`):** Added `ACE_FLAG_INHERITED` (`0x10`) and `explicit_offending_sids` to omit inherited-only ACEs from `/remove:g` (`icacls /inheritance:r` strips all inherited ACEs automatically), plus Windows `sid_is_resolvable` (`ConvertStringSidToSidW` + `LookupAccountSidW`, returning `false` on `ERROR_NONE_MAPPED`). When any non-inherited offending SID is unresolvable, `build_icacls_private_command` emits `icacls "<path>" /reset && icacls "<path>" /inheritance:r /grant:r "*<user>:..." "*S-1-5-18:..." "*S-1-5-32-544:..."` without `/remove:g`: `/reset` clears explicit unresolvable SIDs without calling `LookupAccountSidW` (exits `0`), `/inheritance:r /grant:r` then locks the protected private DACL using locale-independent SIDs, non-elevated PowerShell `Set-Acl` `SeSecurityPrivilege` failures on protected DACLs are avoided, and users keep an inspectable CLI command.
    2. **USB installer sandbox base hint (`packaging/usb/install.ps1` `Get-SandboxBaseFix`):** Already omits inherited-only holders; added `Test-SidResolvable` (`SecurityIdentifier.Translate([NTAccount])`) and `resolvable` tracking in `Get-ForeignRights`. When all explicit holders resolve, keeps `icacls "<dir>" /remove:g ...`; when any explicit holder is unresolvable on a non-root directory, emits `icacls "<dir>" /reset` (exits `0` without `LookupAccountSidW`, avoids `Set-Acl` `SeSecurityPrivilege`, and preserves the `SetAccessControl(` prohibition enforced by `StaticRepositoryChecks`), and returns `$null` for a drive root (`C:\`).
  - **Verification:** `cargo +1.96.0 test --locked -j 4 -p rusty_grid_core --lib` (`313 passed; 0 failed`, including 3 pure cross-platform builder unit tests + live Windows integration test), `cargo +1.96.0 test --locked -j 4 -p rusty_grid_worker --lib sandbox::tests` (`18 passed; 0 failed` under isolated private NTFS `TEMP`), `cargo +1.96.0 test --locked -j 4 -p rusty_grid_master --lib members` (`30 passed; 0 failed` under isolated private NTFS `TEMP`), `tests/test_launcher_scripts.py` `StaticRepositoryChecks` (including `test_windows_powershell_parse_and_non_elevated_acl_helpers` and `test_windows_usb_bug39_sandbox_base_fix_unresolvable_sid`), `tests/test_m1_challenger_hygiene.py` (`5/5 OK`), `cargo fmt --all -- --check`, and `cargo clippy --workspace --all-targets --locked -- -D warnings` (`0` warnings).

- **Evidence:** Discovered during `E-D2` on Windows 11 x86_64 at clean `origin/master` `d88083f2` (claim
  `claims/item/BUG-39__win__20261125T031711167999Z__aa5175b1.json`, report Hub
  `test_runs/win-2_e-d2_2026-11-25.md`). Both the isolated `E-D2` harness (`50/50` runs of
  `cargo test --locked -p rusty_grid_core --lib`, `307 passed; 2 failed`) and a plain developer environment run
  (`%TEMP%`, no `HOME`/`USERPROFILE`/`TEMP` override, no busy loops) fail deterministically in
  `private_file::windows_tests::icacls_printed_remedies_remove_both_inherited_and_explicit_foreign_grants` at
  `crates/core/src/private_file.rs:2135` with:
  `dir remedy failed: stdout=Successfully processed 0 files; Failed processing 0 files` (`stderr=`).
  Reproduced directly with `icacls.exe`: when `%TEMP%` or `%LOCALAPPDATA%` carries an inherited unresolvable
  SID (`S-1-5-21-<domain>-<rid>:(I)(OI)(CI)(RX)` or `(OI)(CI)(M)`), running `icacls <path> /inheritance:r
  /grant:r ... /remove:g "*S-1-5-21-<domain>-<rid>" ...` exits `1332` (`ERROR_NONE_MAPPED`) and modifies `0`
  files; running `icacls <path> /remove:g` or `/remove` on an explicit unresolvable SID also exits `1332`,
  whereas omitting inherited-only unresolvable SIDs (removed by `/inheritance:r`) or running `icacls <path> /reset`
  before `/inheritance:r /grant:r` exits `0`.
- **Problem:** `crates/core/src/private_file.rs` (`icacls_private_file_command`, `icacls_private_dir_command`, and
  `append_icacls_remove_args`, lines `265–299`) appends `/remove:g "*<sid>"` for every offending SID regardless of
  whether the SID is inherited-only (`INHERITED_ACE` `0x10`) or unresolvable via `LookupAccountSidW`. On a Windows
  machine whose `%TEMP%`, `%LOCALAPPDATA%`, or profile directory contains a leftover/unresolvable SID from a
  deleted local/domain account or container, the printed `icacls` remedy fails with `ERROR_NONE_MAPPED` (`1332`)
  and leaves the file or directory unprotected (`packaging/usb/install.ps1:613` `Get-SandboxBaseFix` has the same
  `/remove:g "*<sid>"` pattern for explicit holders).
- **Do:**
  1. Write a failing-first test in `crates/core/src/private_file.rs` covering an inherited unresolvable/foreign SID
     and an explicit unresolvable SID (without requiring an unresolvable SID on the host).
  2. Fix the printed remedy builder (`private_file.rs`: omit inherited-only ACEs from `/remove:g` since
     `/inheritance:r` already strips them, and handle unresolvable explicit SIDs via `/reset` or safe Win32/SDDL
     remediation; check `packaging/usb/install.ps1:613` and existing unit tests).
- **Done when:** the new regression test fails before the fix and passes after, `cargo test --locked -p
  rusty_grid_core --lib` and `cargo test --locked -p rusty_grid_worker --lib sandbox::tests` pass on Windows hosts
  with inherited/unresolvable SIDs as well as CI, and `cargo fmt` + `clippy` pass with 0 warnings.

### LV-15: Release runbook, secret inventory and a second releaser

- **Evidence:** [Design 0058](design/0058-lasting-value.md), D5 and proof run V3. Six releases
  were cut between 2026-11-09 and 2026-11-17. `docs/guides/` has no guide for a release. No file lists the secrets, accounts and
  domains the project depends on. `git shortlog -sn` lists one human author.
- **Problem:** If the owner is away, nobody can cut a release or knows which accounts one needs.
- **Do:**
  1. Write `docs/guides/cut-a-release.md` from the guide template: from the release pull request
     (versions, `CHANGELOG.md`, `fuzz/Cargo.lock`) to the tag, the `release.yml` run, the check of
     the archives against `SHA256SUMS` and, once LV-5 has landed, the attestation.
  2. List every secret, account and domain the project depends on, and who holds each, in the
     same guide. Name the kind of secret and its holder. Never write a value.
  3. Owner: give a second person the rights to merge and to release.
  4. That person cuts one release from the guide alone. Record the date, what was unclear and
     whether the archives verified. This is proof run V3.
- **Done when:** The guide exists and is in the index of `docs/README.md`. Proof run V3 is
  recorded with its date in the status log of design 0058. Until a second person has cut a
  release, the item is Partial.
- **Note (2026-11-18):** Pull request 351 adds `docs/guides/cut-a-release.md`
  (covering wire-change rules, release PR preparation, owner merge and `v*` tag push, `SHA256SUMS`
  and `gh attestation verify` checks, isolated macOS and Windows loopback smoke checks, and the step
  2 accounts and workflow-permissions skeleton table) and adds it to `docs/README.md`. Confirming
  holders in step 2, granting a second person merge/release rights (step 3), and proof run V3
  (step 4) stay with the owner.
- **Note (2026-12-03):** Pull request 532 updated `docs/guides/cut-a-release.md` with the `Q108`
  `release/<X.Y.Z>-q108` branch-pin flow, verified zero-static-secret workflow posture across
  `ci.yml`/`release.yml`/`scorecard.yml`, and the Proof Run V3 second-releaser handoff checklist;
  post-`CI-2` (`#540`) `ci required` and PR-vs-tag `release.yml` target selection are also recorded.
  Steps 2–4 remain owner-gated (item stays `Partial`).

## Phase 14: public launch

The launch steps of [ROADMAP.md](ROADMAP.md) ("Launch") as items. They wait for the stability
release: the exit check of Q80 (E3 of [design 0088](design/0088-evaluation-of-2026-11-17-and-what-finished-means.md)),
the records of TEST-24 and TEST-25 (E7) and one run across two real networks (E5). Until then a
release is for early users who accept its limits (ROADMAP.md, "What is missing").

Order:

1. LAUNCH-1, the gate. Agents hold the open test items; the owner holds TEST-24, TEST-25, the
   second network and the first round of ADOPT-1. Phase 13 (the path to finished, design 0088) runs
   beside it.
2. LAUNCH-2, on the release that passes the gate.
3. LAUNCH-3, then LAUNCH-4.
4. LAUNCH-5.

The second demo of ROADMAP.md (a language model larger than one machine) waits for 0.5.0 and is
not part of this phase.

### LAUNCH-1: Hold the public launch for the stability release and its records

- **Evidence:** Read on 2026-11-17, after release `0.4.1`. The flaky tests TEST-23, TEST-29, TEST-41 to
  TEST-48 and BUG-25 are open; TEST-24 and TEST-25 have no record; no run across two real networks is
  recorded (LINK-1, USB-1c). A first visitor meets exactly these: a red CI, a task that runs twice or
  loses its output after a restart, a link that does not cross their router.
- **Problem:** A launch reaches most people once. If the first run fails, it does not get a second look.
- **Do:** Keep a checklist in this section, updated as each part holds:
  1. The exit check of Q80 holds: every flaky test has an Implemented item with its loop of runs, and
     `master` has seven days of runs for pushes in which no test fails.
  2. TEST-24 and TEST-25 each have one dated record.
  3. One run across two real networks is recorded (LINK-1), with the USB kit if it is used (USB-1c).
  4. The first round of the study of first use (ADOPT-1, Q37) is recorded, and the defects it found that
     stop a first run are fixed.
  5. The release that passes 1 to 4 is tagged (a `0.4.x` with no wire change).
- **Done when:** All five lines hold, each with the record or run that shows it, and the owner names the
  launch date.

### LAUNCH-2: Install and run from the README alone on clean machines

- **Evidence:** Read. The release archives were checked by the people who built them (smoke tests of
  0.4.0 and 0.4.1); nobody has followed only the README on a machine that never had Rust or OxideSwarm.
- **Problem:** Every step that needs knowledge outside the README stops a new user.
- **Do:** On a clean macOS, Windows and Linux machine (a new user account is enough), follow only the
  README's install and quick start with the release archive, up to one task that runs on the other
  machine, then the MCP setup of [guides/mcp-client-setup.md](guides/mcp-client-setup.md) with one coding
  agent, using the install scripts of ADOPT-3 where they exist. Note the time to the first finished task
  and every step where the text was not enough, and fix the text. ADOPT-3 scripts the same measure (M15);
  this item is the walk-through by a person on each system.
- **Done when:** A dated record lists the three systems, the times and the fixes, and a second pass on
  one system needs no knowledge outside the README.

### LAUNCH-3: Record the demo of the user story

- **Evidence:** Step 1 of "Launch" in ROADMAP.md; the run of 2026-11-09 (Phase C) shows the story works
  but is a log, not a demo.
- **Problem:** The user story (an agent on one system runs `cargo test` on a machine with another, and the
  second run is faster) is the reason to try the project, and it is not visible without a demo.
- **Do:** Record a short screen capture (two minutes or less) of a coding agent on one machine that, over
  MCP, runs `cargo test` of a real repository on a machine with another operating system, twice, with the
  second run faster. Keep the run record (commands, versions, times) beside it, and use only numbers
  from that record.
- **Done when:** The video and its run record are published and linked from the record.

### LAUNCH-4: Put the demo, the release and the benchmarks at the top of the README

- **Evidence:** Step 2 of "Launch" in ROADMAP.md.
- **Problem:** A visitor reads the top of the README and leaves.
- **Do:** At the top of `README.md`: one sentence on what the project is, the demo (LAUNCH-3), the
  latest release with its install line, and the BENCH-1 page. Every number links to its run record
  (writing standard rule 6 of [docs/README.md](README.md)). Keep "What is missing" current, and say in
  `docs/SECURITY.md` and the README that no independent security review has been published (LV-6,
  design 0088).
- **Done when:** The README top holds those parts, every link resolves (`ox-mode doc`), and the limits
  match ROADMAP.md.

### LAUNCH-5: Announce the release

- **Evidence:** Step 3 of "Launch" in ROADMAP.md; the research of 2026-11-08 there on launch posts.
- **Problem:** Without an announcement nobody finds the release.
- **Do:** The owner posts a short announcement (for example a "Show HN"): what it is, the demo, how to
  try it in five minutes, and the limits. Answer the first day's questions; turn each defect report into
  an item.
- **Done when:** The post is published and its link and date are in the status log, with the items it
  produced.

## Phase 15: coordination between agents

From [design 0087](design/0087-shared-coordination-state.md) (accepted on 2026-11-17, Q84 to Q86). Several
agents and Claude Code sessions change this repository at once; these items keep them from taking the
same id or changing the same lines unawares, and share what one of them learned. Nothing in the grid
changes.

## Phase 16: Anima Engine as the first workload

From [design 0089](design/0089-anima-engine-first-workload.md). The owner asked on 2026-11-17 that
OxideSwarm support the owner's simulation project, Anima Engine, as far as it can. Anima Engine runs sweeps
of independent trials that each end in a checksum, and a Rust build too heavy for the owner's development
machine. Order: APP-4 (needs nothing built), VERIFY-1, then AX-1 and AX-2 of Phase 13 with Anima Engine as
their first user (Q88), then APP-5.

### APP-4: Trial: Anima Engine trials on the owner's two machines, checksums compared, a sweep through the grid

- **Evidence:** [Design 0063](design/0063-two-directions-in-parallel.md) D5 and design 0089 D1. Anima Engine
  ran the E-SEL1 smoke sweeps of 2026-11-17 on one Mac.
- **Do:** As design 0089 D1: build the headless runner on the Mac and the Windows case machine; run one
  manifest and seed in deterministic mode on the CPU on both and compare checksums; run a sweep through
  `submit` on one and then two workers. Never stage `.env`. A full backend build has hung the owner's
  development machine: build with `-j 2` and only while someone watches.
- **Done when:** A dated record holds the checksums of both machines and the trials per hour on one and two
  workers.
- **Partial (2026-11-18):** the Windows half ran on 2026-11-17 (agent-win, with the owner's yes). The runner
  builds in release on Windows x86_64, and the committed smoke trial gives checksums that differ from the
  Mac's at the same commit and inputs while each system repeats its own (design 0089 D6, VERIFY-2). The
  sweep through the grid (step 3) is BENCH-3 of design 0093; the Mac run of `28c45ef` is the owner's.

### APP-5: Guide: Anima Engine sweeps on OxideSwarm, with a recorded run

- **Do:** `docs/guides/anima-engine-sweeps.md` as design 0089 D5, with GPU and CPU variants and VERIFY-1.
- **Done when:** The guide exists with a recorded sweep and is linked from `README.md`.

## Phase 17: benchmarks worth showing

From [design 0093](design/0093-benchmarks-worth-showing.md). The owner asked on 2026-11-18 whether the
benchmarks are strong enough to show. The records are scripted and honest, but none of them measures a
second machine against the fastest machine alone, offload against the laptop itself, or two machines on
different networks. Every record follows the method of design 0093 D1: the plan is committed before the run,
the baseline is the fastest machine alone, and efficiency is measured against the sum of what each machine
does alone. Order: BENCH-2, BENCH-5, BENCH-3, BENCH-4, BENCH-6, then BENCH-7 before LAUNCH-4.

### BENCH-3: Sweep scaling

- **Evidence:** Design 0093 D2. No record runs real work on two machines against the fastest one alone.
- **Do:** On the Mac and the Windows case machine, as D2: K trials on each machine alone, through the grid
  on each worker, then on both; W1 at K = 200 and, by Q90, the Anima Engine runner (W2) at K = 60. A master
  for the run has a private home, its own port and a secret made for the run. The W2 record also completes
  step 3 of APP-4.
- **Done when:** The records are committed under `benchmarks/sweep/results/` with speedup against the
  fastest machine and efficiency against the sum of both.
- **Partial (2026-11-18, pull request 349):** W1 on both machines, by the plan committed before the run
  (`benchmarks/sweep/plans/2026-11-18-bench-3-w1-two-machines.json`, 120 tasks of 16,000,000 units, one
  warm-up and 3 measured runs). Release 0.4.3 binaries; the plan names 0.4.2, and 0.4.3 shipped the same day
  without a wire change. Each machine alone, best level (median of 3): the Windows case machine (i5-14600KF,
  20 processes) 1.631 tasks/s, the Mac (M5, 10 processes) 1.412 tasks/s. Both through one master on the LAN
  (Windows worker 20 slots, Mac worker 10 slots): 2.233 tasks/s, speedup 1.37 against the fastest machine
  alone, efficiency 0.73 against the sum (3.04 tasks/s); 360 of 360 checksums equal to the local ones, no
  failed task. The plan expected at least 0.85: BENCH-8 finds why. Not done: each worker alone through the
  grid (the plan's step 5 controls), K = 200, and W2 (Q90).

### BENCH-4: Offload against local work

- **Evidence:** Design 0093 D3. BENCH-1 (c) never timed the same command on the Mac itself.
- **Do:** Run `cargo test -p rusty_grid_core --lib --offline` and `cargo build --release --locked --bin
  oxideswarm` locally on each machine and offloaded from the Mac, cold, warm and after a one-line edit, and
  record the CPU seconds the Mac spends in each arm. The ssh arm runs only if Q92 is yes.
- **Done when:** A record holds every arm of D3.

### BENCH-5: Per-task overhead and the break-even task length

- **Evidence:** Design 0093 D4. BENCH-1 (a) measures empty tasks on loopback only.
- **Do:** On the LAN, W1 tasks of 0, 10 ms, 100 ms, 1 s and 10 s on the fastest machine alone and through the
  grid on one and two workers, with one CLI process per task and with one long-lived client.
- **Done when:** A record gives p50 and p95, throughput and efficiency per task length, and the shortest
  length at which two workers beat the fastest machine alone.

### BENCH-6: Two networks

- **Evidence:** Design 0093 D5. No record measures two machines on different networks; design 0054 plans
  clusters across the internet.
- **Do:** With the Mac on a phone's hotspot (the owner switches it) and the Windows worker on the home LAN:
  `doctor --json` (link kind, round-trip time, MB/s), 100 empty tasks, one 100 MiB input, and BENCH-3 with W1
  at K = 50; then the same on the LAN the same day.
- **Done when:** Both records are committed. A relayed link is recorded as it is.

### BENCH-7: Benchmark headlines at the top of the README

- **Evidence:** Design 0093 D6. `README.md` links the hand-typed interconnect report as the comparative
  benchmark.
- **Do:** Lead the "Measured" table of `README.md` with the headlines of BENCH-3 to BENCH-6, each linked to
  its record. Handle the interconnect report by Q91 (default: unlink it from the README and keep the file
  with its header).
- **Done when:** The first "Measured" rows link to the records, and `ox-mode doc` passes.

### BENCH-9: Split the per-machine cost of running W1 through the grid into task process time and slot idle time

- **Evidence:** BENCH-8: each worker alone through the grid reaches about 0.78 of its machine alone. On the
  Windows case machine the master on another machine over the LAN costs 0.16 (about 3 s more per task than
  with the master on the same machine); on the Mac, with the master on the same Mac, 0.16 remains after the
  0.05 of the default task priority.
- **Problem:** The records keep only the median submit-to-result time per run, so they cannot tell whether a
  task process runs slower through the grid (priority, heat, cores) or whether slots stand idle between
  tasks (the round trip from one result to the next assignment).
- **Do:**
  1. The harness records, per grid run, the sum of the worker-reported task times, the slot seconds
     (slots times wall time), their ratio, and per worker the mean and median task time; per local level the
     mean and median time of a task process. It also samples for cargo and rustc processes during each run
     and records what it saw.
  2. Under a plan committed first: the Windows worker alone with the master on the Mac over the LAN, and
     with the master on the same machine; the Mac worker alone, and the Mac's local sweep at 10 processes,
     back to back.
  3. If slots stand idle on the LAN path, find which step of the round trip takes the time (master and
     worker logs at debug level for a few tasks).
- **Done when:** The records split the per-machine cost into process time and idle time on both machines,
  and this section names the cause of the LAN cost on Windows and of the open 0.16 on the Mac, or the change
  that closes them.
- **Partial (2026-11-18, pull request 354):** Step 1 implemented (`benchmarks/sweep/bench_sweep.py`,
  record format 2): grid runs record `task_time_sum_s`, `task_time_missing`, `slot_seconds`, `utilization`, and
  per-worker `tasks`, `mean_s`, and `median_s` (over succeeded tasks); local runs record `task_time_mean_s` and
  `task_time_median_s` per run and level; and a low-rate sampler watches for `cargo` / `rustc` during each run
  (`competing_processes`). Steps 2 and 3 (the live runs on Windows and Mac under a committed plan, and debug-log
  round-trip breakdown if idle slots remain) are next.

## Phase 18: 0.5.0, language model serving across machines

Added as a draft on 2026-11-19 and updated on 2026-11-24 for the owner decisions of pull request 442 (Q41,
Q54, Q60 to Q63, and Q98; pull request 368). The owner approved on 2026-11-19 that the coordinator prepares
release `0.5.0` beside the stability release. The items come from
[design 0038](design/0038-large-language-model-inference.md) (LLM-1 to LLM-5),
[design 0056](design/0056-frontier-program.md) (LLM-6 to LLM-8, R14),
[design 0061](design/0061-first-application-model-tunnel.md) (APP-1, LLM-9 to LLM-11),
[design 0062](design/0062-model-weights-into-remote-memory.md) (R15 to R18, LLM-12, LLM-13),
[design 0064](design/0064-research-of-2026-11-13-and-route.md) (R21) and
[design 0067](design/0067-multi-node-llm-serving-and-admission.md) (R22, LLM-14, FEAT-9b). LLM-15 comes from the
owner's question of 2026-11-20 and the first session of
[benchmarks/model-bringup](../benchmarks/model-bringup/README.md). Each item keeps the id and the meaning its
design gives it. Every item is outside the stop line of
[design 0088](design/0088-evaluation-of-2026-11-17-and-what-finished-means.md) (D1), so its Line is Out.

The gate:

- **Q80 (decided on 2026-11-17).** No item of this phase is built before the stability release, the
  `0.4.x` release whose exit check is under "Stability" in [ROADMAP.md](ROADMAP.md).
- **Q54 (decided yes on 2026-11-24).** No model item is built before spike R21 has a record, and an item
  closes where Mesh-LLM already does the work, in favour of running Mesh-LLM as a service. Part 1 of R21
  (reading Mesh-LLM's documents and code) is assigned to an agent; part 2 stays with the owner.
- **Decisions of 2026-11-24 and 2026-11-19.** On 2026-11-24 (pull request 442) the owner also decided Q41
  (build LLM-9 before LLM-6 and let LLM-4 reuse it, if APP-1 records show the remote model is worth using),
  Q60 to Q63 at their recommended defaults (Q60: expand APP-1 with R22 on each GPU machine; Q61: admission in
  LLM-14 counts prompt plus answer tokens as well as requests; Q62: usable GPU memory in FEAT-9b; Q63: direct
  fast links after single-hop LLM-9, outside the first `0.5.0`), and Q98 (trial APP-1 runs first with a coding
  agent while LIVA is on hold). Q43 was closed as display only on 2026-11-19 by Q96.
- **Remaining open decisions** gate single items, and the Owner column names them: Q42 (design 0061,
  encryption per hop vs end to end with ENROLL-1), Q45 to Q47 (design 0062, LLM-12, LLM-13 and LLM-5) and Q14
  (credits or units in LLM-11; first version displays using ROADMAP.md's default).
- The spikes and trial APP-1 build nothing in the product ("Before 0.5.0 has items" in ROADMAP.md). They
  run on the owner's machines (apart from R21 part 1).

The order:

1. Q41, Q54, Q60 to Q63 and Q98 are decided; the owner answers Q45 to Q47 before LLM-12, LLM-13 and LLM-5,
   and Q42 before clusters of several owners use LLM-9.
2. R21. R15, R16 and R17 in any order, and R18 with them or after them. The spike part of LLM-15 at
   any time after R21; it builds nothing.
3. APP-1 Part A, in the same sitting as R14 and the two-machine run of R22.
4. After the stability release and R21: FEAT-9b and LLM-1 (closed or narrowed if R21 covers it); LLM-9 (once
   APP-1 records show the remote model is worth using, Q41); LLM-14 (Q61); LLM-6 (closed or narrowed if R21
   covers it); LLM-3.
5. LLM-12 and LLM-13, if the stop rules of R15 and R17 leave them open.
6. LLM-2, LLM-4 after R16, and LLM-5 with the head rule of design 0062 (Q45, Q47).
7. LLM-7 after SCALE-3, LLM-8, LLM-10 after ENROLL-1, and LLM-11 last.

Which items ship in `0.5.0` is not decided. A release takes what is merged
([design 0076](design/0076-protocol-compatibility-and-release-train.md), D1). FEAT-9b, LLM-2, LLM-4,
LLM-9 and LLM-14 change the wire format, and each such merge is followed by a release within 48 hours. SCALE-3
keeps its row in Phase 7. EDU-1 and EDU-2 (design 0056, classroom) and TRAIN-1 to TRAIN-5 and R19
([design 0045](design/0045-distributed-training.md), training) are not in this phase.

### R21: Spike: what Mesh-LLM already does of the planned model items

- **Evidence:** [Design 0064](design/0064-research-of-2026-11-13-and-route.md) D3 and finding 19. Its
  work-item table lists R21 as Planned. No record under `benchmarks/` names Mesh-LLM.
- **Problem:** LLM-1, LLM-6, LLM-12 and LLM-13 may repeat work that another open project already does
  (G4 of design 0064). By Q54 (decided yes on 2026-11-24), no model item is built before this record exists.
- **Do:**
  1. Part 1 (assigned to an agent): read Mesh-LLM's documents and code for how a model reaches a node, whether
     a node needs the file, how a request is routed, how a model is split, what authenticates a node, and which
     systems it runs on.
  2. Part 2 (owner): install it on the owner's two machines, outside the grid. Read its access control before
     it listens beyond loopback. Serve one model.
  3. Record its version and licence.
- **Done when:** The table of design 0064 D3 (planned item, what Mesh-LLM does, what is left) is in
  that record's status log, with a dated record under `benchmarks/`. Each item it covers is closed or
  narrowed here, by Q54.

### APP-1: Trial: a coding agent on a Mac (LIVA later, Q98), the model on another machine, over an SSH forward

- **Evidence:** [Design 0061](design/0061-first-application-model-tunnel.md) D3, including "Changed by Q98
  (2026-11-24)". The owner decided Q40 on 2026-11-11 (the trial comes before any build item of design 0061)
  and Q98 on 2026-11-24: LIVA is on hold until after the current projects because its desktop build likely stops
  at start-up and its "Cloud" provider (KH-1) has no code, so APP-1 runs first with a coding agent against an
  OpenAI-compatible endpoint (for example aider or opencode; the choice is recorded with the trial) and LIVA
  follows as the second application. Design 0061's "Trial records" section says "None yet". The trial needs
  nothing from this repository.
- **Problem:** Nobody knows whether a coding agent on a Mac (and later LIVA) is good enough to use when another
  machine computes its model. By Q41 (decided on 2026-11-24), LLM-9 is built only if the trial records show
  that the remote model is worth using.
- **Do:** As design 0061 D3 ("Changed by Q98 (2026-11-24)"):
  1. Part A. On the second machine, a model server listens on loopback. On the Mac, an SSH local forward maps
     `127.0.0.1:<PORT>` to it. Run a load generator against `http://127.0.0.1:<PORT>/v1` (AIPerf, as in spike
     R22, or a streaming request sent with `curl`), then the same suite with the model on the Mac where it fits
     (`liva_eval --provider cloud --api-base http://127.0.0.1:<PORT>/v1` runs when LIVA follows later).
  2. Run R14 and the two-machine run of R22 in the same sitting where the owner can.
  3. Part B. The coding agent on the Mac makes a real change in a repository (an edit that a test checks), once
     with the model on the second machine and once, where the Mac can hold it, on the Mac; then stop the second
     machine in the middle of an answer and write down what the agent does. Record the agent and its version,
     the task, whether the test passed, and how many requests the agent sent. Once LIVA starts on macOS and
     has KH-1, run its typed and spoken questions and middle-of-answer stop as the second application (using
     LLM-9 instead of SSH if it exists by then).
- **Done when:** "Trial records" of design 0061 holds a dated entry for Part A and one for Part B,
  each with the fields that D3 and Q98 list, and no host name, user name or address.
- **Partial (2026-12-05, PR #590):** Recorded the two-machine P2P coding-agent + remote RTX GPU model
  server trial in `benchmarks/model-bringup/2026-12-05-app1-two-machine-p2p-trial.md` and updated
  [design 0061](design/0061-first-application-model-tunnel.md) and `benchmarks/model-bringup/README.md`;
  LIVA follow-up remains under Q98.

### R22: Spike: the concurrency knee of a model server, reached from another machine

- **Evidence:** [Design 0067](design/0067-multi-node-llm-serving-and-admission.md) D5.
- **Partial (2026-11-16, pull request 254):** session 8 of
  [benchmarks/model-bringup/README.md](../benchmarks/model-bringup/README.md) holds one record, with
  `llama-server` and AIPerf both on the GPU machine (an RTX 5060 Ti with 16 GiB). Output peaks at
  `C = 16` for `chat` and at `C = 8` for `coding`. At `coding` `C = 32` the shared cache ran out: the
  server ended the answers early, and `llamacpp:requests_deferred` stayed 0.
- **Problem:** R22 asks for the curve as a client on the Mac sees it, through the forward of APP-1. By Q60
  (decided on 2026-11-24), the 2026-11-16 record is the start and each GPU machine that serves a model gets
  one; the defaults of LLM-14 come from those curves.
- **Do:** Repeat session 8 with AIPerf on the Mac, through the SSH forward of APP-1: the same server
  build, model and levels (`C = 1, 2, 4, 8, 16, 32`, `3 * C` warm-up, `10 * C` measured). At each level
  record prompt plus answer tokens against the size of the server's pool.
- **Done when:** A second dated record in session 8 holds the same tables for the two-machine path, and
  the status log of design 0067 says whether its knees match those of 2026-11-16.

### R14: Spike: where the time goes from an empty machine to the first token

- **Evidence:** [Design 0056](design/0056-frontier-program.md) D9. Session 1 of
  [benchmarks/model-bringup/README.md](../benchmarks/model-bringup/README.md) (2026-11-11, one Mac, a
  small decision model) is not the method of R14. Session 3, the method of R14, is Planned. The
  master's blob store is bounded to 4096 MiB (`DEFAULT_BLOB_STORE_MAX_BYTES`,
  `crates/master/src/blob_store.rs`) and a worker's cache to 2048 MiB (`DEFAULT_BLOB_CACHE_MAX_BYTES`,
  `crates/worker/src/blob_cache.rs`), at or below the size of a 4 GiB model file.
- **Problem:** Without the split into fetch, load and first token, nobody knows which comes first: LLM-7
  for the fetch, a note in the guide of LLM-1 for the load, or the application's own plan for the first
  token.
- **Do:** As design 0056 D9, on two of the owner's machines, each segment from a committed script:
  1. Fetch a model file of about 4 GiB by a plain copy over SSH, by `submit --input`, and by
     `submit --input` a second time.
  2. Load `llama-server` until `/health` answers, after a restart of the machine and on a second start,
     with `--load-mode mmap` and with `--load-mode none`.
  3. First token for one prompt with a long fixed prefix: first and second request, with and without
     `--cache-prompt`, and after a slot restore.
  4. State the `--blob-store-mb` and `--blob-cache-mb` values used.
- **Done when:** Session 3 holds a dated record that names the slowest segment.

### R15: Spike: the cost of pushing weights through llama.cpp's RPC backend

- **Evidence:** [Design 0062](design/0062-model-weights-into-remote-memory.md) D2, rows 1 to 3 and 13.
  Session 4 of [benchmarks/model-bringup/README.md](../benchmarks/model-bringup/README.md) is Planned.
  Nothing in this repository speaks llama.cpp's RPC protocol (row 23).
- **Problem:** If upstream's push of weights reaches 95 % of the tokens per second of a local file,
  LLM-12 is not needed for speed, and LLM-4 serves case 1 of design 0062.
- **Do:** Steps 1 to 6 of R15 in design 0062 D2, under its conditions: llama.cpp built from source at
  one upstream commit of November 2026 or later with `-DGGML_RPC=ON`, a network with no other device, a
  firewall rule that limits the RPC port to the peer, `GGML_RPC_NO_RDMA=1`, and AC power.
- **Done when:** Session 4 holds a dated record from a committed script, and the status log of design
  0062 holds the result of the stop rule.

### R16: Spike: whether `ggml-rpc-server` survives a connection through a relay

- **Evidence:** Design 0062 D2 and rows 5, 24, 27 and 28. Upstream issue 26680 reports that the RPC
  server ends when a relay such as `ssh -L` reaches it, and was closed as not planned. Session 5 of
  `benchmarks/model-bringup/README.md` is Planned.
- **Problem:** The tunnel of LLM-4 is such a relay. Design 0062 holds LLM-4 unsized until the cause is
  known.
- **Do:** R16 as design 0062 D2 writes it: the RPC server on loopback on each target system, as a native
  program (on Windows not inside WSL2); through an `ssh -L` forward, a connection that sends nothing,
  then a real load; the same through a relay that is not SSH; if the server ends, the two variants of
  row 24.
- **Done when:** Session 5 holds a dated record that says, for each step and system, whether the server
  process lived, with its last log lines, and the status log of design 0062 holds the stop rule's result.

### R17: Spike: a quantised model built from memory with `llama_model_init_from_user`

- **Evidence:** Design 0062 D2 and rows 9 and 16 to 19. By the source, a quantised model keeps its types
  and each tensor has its device buffer when the callback runs. No run confirms it. Session 6 of
  `benchmarks/model-bringup/README.md` is Planned.
- **Problem:** LLM-12 rests on this call. If a quantised model does not load this way, or the load needs
  a second full copy of the weights in RAM, LLM-12 closes and case 1 uses a file.
- **Do:** The throwaway program of R17, on each system that will be a target: the metadata from the
  first bytes of the file with `gguf_init_from_buffer`, and a callback that fills each tensor part by
  part from memory. Record the callback order against the file order, each tensor's type and size, the
  device buffer, the peak memory against a load from the file, and the first 64 tokens of a greedy reply
  against the file load. List the places in `llama-server` that a patch for design 0062 D3 would touch.
- **Done when:** Session 6 holds a dated record, and the status log of design 0062 holds the stop rule's
  result.

### R18: Spike: the cost of a boundary in a split whose head has a GPU

- **Evidence:** Design 0062 D2, D5 and rows 11, 21, 26 and 31. Session 7 of
  `benchmarks/model-bringup/README.md` is Planned.
- **Problem:** The rule that the head of a split runs on the stronger worker (design 0062 D5, the proposed
  text for LLM-5) and the answer to Q47 rest on a measurement nobody has made.
- **Do:** R18 as design 0062 D2 writes it: a model that fits the head alone, whole and then split in
  halves; a model that fits only when split, if the two machines allow one; the head on the other
  machine; the head's own GPU first in the device order; and one run with prima.cpp for a model that
  fits neither machine. Record time to the first token for a prompt of about 4096 tokens, tokens per
  second, and the bytes for one reply token. A head on a Mac loads without mapping the file.
- **Done when:** Session 7 holds a dated record, and the status log of design 0062 holds the stop rule's
  result.

### FEAT-9b: Report usable GPU memory live, not the configured total

- **Evidence:** [Design 0067](design/0067-multi-node-llm-serving-and-admission.md) D2 and Q62 (decided yes on
  2026-11-24). The status log line of FEAT-9a (2026-11-15) leaves FEAT-9b open, and
  [design 0068](design/0068-task-vram-accounting.md) lists live free GPU memory as a non-goal.
  `WorkerMessage::Heartbeat` (`crates/core/src/protocol.rs`) carries `ram_available_mb` and no GPU
  memory. `WorkerCapabilities::vram_mb` (`crates/core/src/capabilities.rs`) comes from `worker
  --vram-mb` or the config file (`crates/cli/src/cli_app/worker.rs`), not from a probe.
  `WorkerCapabilities::satisfies` and the static fit in `crates/master/src/worker_index.rs` compare a
  task's `vram_mb` with that figure.
- **Problem:** A worker whose GPU a model server already holds still takes a task that asks for the GPU
  memory it had when empty. On the R22 machine the idle server held 13,416 MiB of 16,311 MiB. A Mac
  reports no GPU memory unless its owner sets `--vram-mb`.
- **Do:**
  1. A design record for the probe and its wire form, following
     [design 0040](design/0040-protocol-versioning.md) and the window rule of
     [design 0083](design/0083-one-version-window.md).
  2. The worker probes usable GPU memory, by Q62: on Windows `IDXGIAdapter3::QueryVideoMemoryInfo`
     (`Budget - CurrentUsage` of the local segment); on macOS `MTLDevice.recommendedMaxWorkingSetSize`,
     bounded by free memory; on Linux NVML `free`, or `/sys/class/drm` on AMD, times a ceiling of 0.90.
  3. The worker reports it with its heartbeat. The new field goes into the public enum, both mirror
     enums and all four `From` impls.
  4. The scheduler places a task's `vram_mb` against the usable figure, less what it has reserved.
- **Done when:** On a Windows worker with an NVIDIA GPU and on a Mac, `workers --json` shows the usable
  figure fall when a model server starts, and a placement test keeps a task waiting whose `vram_mb`
  exceeds the usable figure while the configured total would admit it.

### LLM-1: Expert routing through local model servers

- **Evidence:** [Design 0038](design/0038-large-language-model-inference.md) D1. `worker --tag` and
  `submit --require-tag` exist (`crates/cli/src/cli_app.rs`, `crates/core/src/placement.rs`).
  `docs/guides/` holds no guide for a model server, and `scripts/` no example for one.
- **Problem:** A user with a model server on a strong machine has no written way to send it a prompt
  through the grid.
- **Do:** As design 0038 D1: a guide in `docs/guides/`, an example script that posts a prompt to the
  loopback model server of the tagged worker and prints the reply, and an MCP usage note. The reply
  arrives when the task ends and is capped by the output limit; the guide says so. Close or narrow the
  item if R21 shows that Mesh-LLM does this (Q54, decided yes on 2026-11-24).
- **Done when:** The guide and the script send a prompt to the tagged worker and print the reply, and
  the integration test of design 0038 D1 (a stub HTTP model server behind a tagged worker) passes.

### LLM-15: Spike: Laya as a fast router in front of the model services, then a decision

- **Evidence:** Laya ([model card](https://huggingface.co/convaiinnovations/laya), Apache-2.0) scores
  a fixed list of labels in one forward pass and generates no text, so it cannot answer with a label
  outside the list. Its checkpoints: the root (ModernBERT-large, about 421M parameters, English),
  `multilingual` (mmBERT-base, about 322M parameters, 1,024 tokens) and `typed-decisions`, for which
  its authors report 0.766 accuracy on their own 2,000-decision benchmark. Session 1 of
  [benchmarks/model-bringup](../benchmarks/model-bringup/README.md) (2026-11-11, Apple M5, checkpoint
  `multilingual`): one decision median 17.7 ms (n=100), warm load 2.09 s, 18 of 20 Vietnamese
  sentences sorted correctly into "command" and "question", the same labels over six passes, and
  probabilities that do not separate right answers from wrong ones.
- **Problem:** In this phase the user picks the model service for every request (a tag in LLM-1, a
  name in LLM-9, a model in LLM-6). A request that a small model on the caller's machine could answer
  still waits for a large model split across machines, and no item decides per request. A generative
  model used as a router would add its own latency and could answer outside the list of routes.
- **Do:** A spike on the owner's machines, then a decision. It builds nothing in the product.
  1. A labelled set of 200 requests in English and Vietnamese for three or four routes (for example:
     a small local model, the large model, a request that needs a tool, a request to refuse),
     labelled by the owner, with no private data.
  2. Accuracy of `multilingual` and `typed-decisions` with no fine-tuning, then after fine-tuning on
     half of the set, measured on the other half; temperature calibration, and the probability
     under which a request goes to the large model.
  3. Time per decision on the processor of each machine (median of at least 100, the model loaded
     once) and the memory the process holds; the Dell under its memory rules.
  4. One record per machine under `benchmarks/model-bringup/results/`, with the record rules of
     session 1 (no host name, user name or path).
  Decision: build the router (as part of LLM-6 or LLM-9, with its own design record) only if the
  fine-tuned accuracy on the held-out half is at least 0.95 with the rule "unsure goes to the large
  model", and the median time per decision is under 50 ms on the slowest machine; otherwise close
  the item with the record. A built router runs first as a Python task or service of a worker, with
  no new Rust dependency; an ONNX path in Rust only if that later pays. Laya never decides a merge,
  a placement, an admission or anything about security: even a good router is wrong about one
  request in twenty. A batch classification run with Laya is also a candidate workload for the
  campaigns of design 0094 (the road to a shared research grid); that is not part of
  this item.
- **Done when:** The records exist, and LLM-15 is either closed with them or replaced by a build item
  that has a design record.

### LLM-9: Named model services and a client tunnel

- **Evidence:** [Design 0061](design/0061-first-application-model-tunnel.md) D4. A client connects only
  to the master (`connect_master`, `crates/cli/src/connect.rs`). On QUIC a client connection is one
  stream tagged `STREAM_CLIENT`, and `crates/core/src/transport.rs` defines no other stream kind for it.
  No `--serve` flag exists, and `serve:` is not among the eleven `RESERVED_TAG_PREFIXES`
  (`crates/core/src/placement.rs`). Blobs already move off the inbound loop (`BlobService`,
  `crates/master/src/server.rs`), a pattern a tunnel can follow. Design 0067 D1 finds the count of open
  tunnels a poor load measure (Q61, decided on 2026-11-24; LLM-14).
- **Problem:** A program on one machine cannot reach a model server on another machine's loopback
  through the grid, and the model server must never listen beyond loopback.
- **Do:** As design 0061 D4, once APP-1 records show the remote model is worth using (Q41, decided on
  2026-11-24):
  1. `worker --serve <NAME>=127.0.0.1:<PORT>`, repeatable. The worker adds the tag `serve:<NAME>`, and
     `serve:` joins `RESERVED_TAG_PREFIXES`. A worker without `--serve` refuses every tunnel.
  2. `oxideswarm llm connect --service <NAME> [--listen 127.0.0.1:<PORT>]` listens on loopback only.
  3. The master joins a client tunnel connection and a worker tunnel connection. Bytes pass in bounded
     chunks, and a close on one side closes the other. No retry.
  4. On TCP a connection type of its own (handshake, then AEAD records); on iroh a stream kind of its
     own. Caps per worker and on the master, and an idle close.
  5. Wire change: new variants in both mirror enums and all four `From` impls, a `ProtocolCapabilities`
     bit, and a protocol version bump. The master is upgraded first.
  6. The guide says that a task under `--isolation off` or `fs` can reach the worker's loopback ports,
     and that `fs+net` closes that. ENROLL-1 comes first for a cluster of several owners (Q42).
- **Done when:** An unchanged OpenAI client on one machine streams a reply from a loopback model server
  on another, the integration tests of design 0061's test plan pass, a worker without `--serve` refuses,
  and part B of APP-1 runs again through the tunnel with both sets of times recorded.

### LLM-14: Knee-point admission and interactive versus batch bands

- **Evidence:** [Design 0067](design/0067-multi-node-llm-serving-and-admission.md) D1 and Q61 (decided yes on
  2026-11-24). The R22 record of 2026-11-16 found a knee on both workloads, and found that on llama.cpp a
  full cache pool ends answers early while `llamacpp:requests_deferred` stays 0.
  `crates/master/src/metrics.rs` exports Prometheus metrics (ECO-4). Nothing admits or queues model requests.
- **Problem:** Above the knee more requests at once lower total output and multiply the time between
  tokens. An interactive request (for example LIVA or a spoken reply) needs a short time between tokens, and
  batch clients (agents or a class) want total output.
- **Do:** As design 0067 D1 and Q61, with the R22 finding:
  1. An optional loopback `--serve-metrics <NAME>=http://127.0.0.1:<MPORT>/metrics`; the worker reports
     three numbers with its heartbeat and reads no prompt or reply. This is a wire change, under the
     same rules as FEAT-9b.
  2. Without engine metrics, a `max_inflight` per service, its default from R22.
  3. An admission budget that counts prompt plus answer tokens against the server's pool as well as the
     count of active requests, because the R22 record shows a request count alone misses answers cut short.
  4. Two bands on the gateway or tunnel: `interactive` (LIVA) up to `max_inflight`, `batch` (agents, a
     class) up to a lower watermark. Queue depth goes out through `metrics.rs`.
- **Done when:** Under a burst of 32 requests in an integration test, the worker's in-flight count stays
  at or below `max_inflight`, no request is dropped, and an `interactive` request passes queued `batch`
  requests.

### LLM-6: OpenAI-compatible gateway

- **Evidence:** [Design 0056](design/0056-frontier-program.md) D5. Design 0061 D7 proposes that its
  streaming version uses LLM-9 and comes first (Q41, decided yes on 2026-11-24). The master's HTTP router
  (`crates/master/src/web_ui.rs`) serves `/`, `/metrics`, `/api/*`, `/ws` and SSE, and no `/v1/` route.
- **Problem:** An unchanged OpenAI-compatible client cannot reach a model on the grid.
- **Do:**
  1. `oxideswarm llm serve` offers the chat completion and model list routes. It listens on loopback by
     default, and any other address needs a token under the dashboard's policy.
  2. Each request goes to a worker that holds the model. A queue per model is bounded, and a limit per
     client keeps one user from taking every worker. Placement follows LLM-14 (Q61, decided on 2026-11-24).
  3. By Q41 (decided on 2026-11-24), the first version streams through LLM-9 to a model server the owner
     starts by hand rather than waiting for non-streaming tasks or LLM-2 and LLM-4.
  4. Close or narrow the item if R21 shows that Mesh-LLM does this (Q54, decided yes on 2026-11-24).
- **Done when:** An unchanged OpenAI client completes a chat through the gateway, and requests spread over
  two workers.

### LLM-3: Memory-aware placement for model services

- **Evidence:** [Design 0038](design/0038-large-language-model-inference.md) D3 and design 0067 D2. Part of
  D3 exists: `TaskRequirements` has `ram_mb` and, since FEAT-9a, `vram_mb` (`crates/core/src/task.rs`);
  the heartbeat reports free RAM; `WorkerCapabilities::satisfies` (`crates/core/src/capabilities.rs`)
  checks both against the totals a worker advertises; and `required_vram_mb` (`crates/master/src/scheduler.rs`)
  applies the `Generative3D` VRAM presets when `--vram-mb` is omitted (3D-2, Implemented,
  [design 0105](design/0105-3d2-vram-blender-routing.md)). Live usable GPU memory (FEAT-9b) and model-service
  sizing do not exist yet.
- **Problem:** A model service needs room for its weights, its cache and a margin. Placement against the
  total admits a model that does not fit: in design 0067, 218 GiB of weights took 231.35 GiB at idle.
- **Do:**
  1. Place a long-lived service by FEAT-9b's usable GPU memory and by free RAM.
  2. Add the sizing rule of design 0067 D2 to the guide and to the `llm` commands that place a model:
     `vram_mb = weights_mb + kv_cache_mb(max_model_len, kv_dtype_bytes, max_seqs) +
     workspace_margin_mb`.
  3. Reuse the placement mechanism of FEAT-9a and 3D-2 so 3D tasks and models share one path (design 0038 D3).
- **Done when:** The placement tests of design 0038 D3 pass, including a task that no worker can hold,
  and a model service whose computed `vram_mb` exceeds the usable memory of every worker waits.

### LLM-12: The runner: a model server that takes its model from a stream

- **Evidence:** [Design 0062](design/0062-model-weights-into-remote-memory.md) D3. The owner decided Q44
  on 2026-11-11 (weights go from the file on one machine into the memory of another, with no file written
  there first) and Q54 on 2026-11-24 (wait for R21, close if Mesh-LLM covers it). No code in this repository
  links llama.cpp, and design 0038 rules out shipping llama.cpp binaries. Upstream `llama-server` never calls
  `llama_model_init_from_user` (row 10).
- **Problem:** A worker without the model file cannot run the model without a copy on its disk first.
- **Do:** As design 0062 D3, after R21 and R17, by Q46 (recommended: way 1):
  1. A patch to `llama-server` that loads from a stream, offered upstream and kept as a patch file for
     one named commit, in a directory outside the Cargo workspace. The worker's owner builds it.
  2. Two loopback ports, the API and a load port, both named with `worker --serve` (LLM-9).
  3. The runner counts and checks the bytes, refuses an offer above the owner's bound before it
     allocates, and ends its own process on a failed fetch or a wrong digest.
  4. Close the item if R17 or R21 meets its stop rule. If R15 reaches 95 % of the local baseline, LLM-12 is
     not needed for speed and LLM-4 serves case 1 (the stop rule of R15); weigh the item again then.
- **Done when:** A quantised model loads from a stream on each target system, a record shows G2 of design
  0062 (at least 95 % of the tokens per second of a local file), and a stopped runner leaves the GPU
  memory free.

### LLM-13: `llm push`: weights by tensor through the tunnel, with a cache on the target

- **Evidence:** Design 0062 D4. `BlobId` is a BLAKE3 digest (`crates/core/src/blob.rs`), transfers run
  in 4 MiB parts (`BLOB_CHUNK_BYTES`, `crates/core/src/blob_transfer.rs`), and the worker's cache
  verifies an entry when it reads it (`crates/worker/src/blob_cache.rs`). A file sent with
  `submit --input` is written to the master's store, the worker's cache and the sandbox before a task
  reads it.
- **Problem:** Sending a model with `submit --input` writes it three times, and the master stores a copy.
- **Do:** As design 0062 D4, after R21 (Q54): `oxideswarm llm push --service <NAME> --model <GGUF>`
  indexes the GGUF with one `BlobId` per tensor, sends the header bytes and the list through a tunnel of
  LLM-9, receives the list of what the target lacks, and sends each tensor when the loader asks for it. The
  runner checks each BLAKE3 digest before use and writes set tensors to a bounded cache after the load. The
  first frame carries a version. No new grid message.
- **Done when:** The integration tests of design 0062's test plan pass with a stub runner (a first push
  sends every tensor, a second sends none, a cut leaves the finished tensors in the cache, a changed byte
  is refused), and a record shows G1 and G3.

### LLM-2: Service tasks

- **Evidence:** [Design 0038](design/0038-large-language-model-inference.md) D2, refined by design 0064
  (finding 13), design 0062 (D5, item 6) and design 0067 (D3). `TaskSpec` (`crates/core/src/task.rs`)
  has `Command`, `ShellScript`, `RustCompilation`, `GpuCompute`, `BuiltinTest`, `Generative3D` and
  `AutoRig`, and each ends before its result is sent (`crates/worker/src/runner.rs`). FEAT-1 and FEAT-8,
  which design 0038 names as needs, are Implemented.
- **Problem:** A model server has to keep running, say when it is ready, and stop with its whole process
  tree. No task kind does that.
- **Do:**
  1. A task kind that runs until it is cancelled, with a readiness check on a loopback port or an HTTP
     path, and `Starting`, `Ready` and `Failed` reports.
  2. A bounded restart policy with backoff, time limits on the start and between reply tokens, liveness
     read from the process and never from an RPC port.
  3. A cancel kills the process tree (`crates/worker/src/process_tree.rs`), and a lost worker requeues
     the service. A readiness port bound beyond loopback is refused.
  4. Wire change: the variant in both mirror enums and all four `From` impls, behind a
     `ProtocolCapabilities` bit, with a design record. By Q54 (decided yes on 2026-11-24), build items wait
     for R21 and close where Mesh-LLM already covers them in favour of running Mesh-LLM as a service.
- **Done when:** The tests of design 0038 D2 pass (start, readiness, restart limit, cancel of the process
  tree, requeue after worker loss), and a service survives a worker restart by requeue.

### LLM-4: Authenticated tunnel for llama.cpp RPC traffic

- **Evidence:** [Design 0038](design/0038-large-language-model-inference.md) D4. Design 0061 D7 proposes
  that LLM-4 reuses the tunnel of LLM-9 (Q41, decided yes on 2026-11-24). Design 0062 rows 5, 24, 27, 28 and
  30 bear on it, and R16 gates its size. `crates/core/src/transport.rs` defines `STREAM_CONTROL`,
  `STREAM_DATA` and `STREAM_CLIENT`, and nothing forwards a TCP port.
- **Problem:** The head of a split model has to reach `ggml-rpc-server` on other workers, and that port
  has no authentication, so it must never leave loopback.
- **Do:** As design 0038 D4, with the connection of LLM-9 (Q41): RPC servers on loopback, one tunnel for each
  server and no probe of its port (design 0062 row 28), the handshake and AEAD records on TCP, a stream kind of
  its own on iroh, and no 64 MiB message frame as the unit. Size it after R16 has a record. Add a script that
  measures the tunnel against plain loopback.
- **Done when:** The tests of design 0038 D4 pass (an echo through the tunnel with and without the secret,
  and the remote port is unreachable without the tunnel), and a committed script records the tunnel's
  throughput.

### LLM-5: `llm up` and `llm down` for a split model, with the head on a worker

- **Evidence:** Design 0038 D5. Design 0062 D5 proposes the head rule (Q45) and the master on the head's
  machine (Q47). Design 0067 D4 proposes direct links between workers (Q63, decided on 2026-11-24: after
  single-hop LLM-9 works, not part of the first `0.5.0`). The `Commands` enum of
  `crates/cli/src/cli_app.rs` has no `llm` subcommand.
- **Problem:** A model larger than one machine runs today only by hand-edited commands on each machine and
  an RPC port without authentication.
- **Do:**
  1. `oxideswarm llm up --model <GGUF> [--workers <N>]` picks workers by free memory (LLM-3), starts
     `ggml-rpc-server` as a service task on each (LLM-2), opens the tunnels (LLM-4), starts the head and
     prints the local URL of its API. `llm down` stops all of it.
  2. If Q45 accepts design 0062 D5: the head is the chosen worker with a GPU of its own and the most
     free memory, and not the asking machine unless it is that worker. The supervisor starts the whole
     pipeline again in order, with time limits on the load and between reply tokens.
  3. Refuse a set of llama.cpp builds from different commits. Never split a model that one worker can
     hold. Q47 decides where the master runs.
- **Done when:** The live run of design 0038's test plan (llama.cpp on a Mac and a Windows machine) is
  recorded with its commands and output.

### LLM-7: Model distribution and model choice by probe

- **Evidence:** Design 0056 D5. A worker fetches blobs only from the master's store
  (`crates/worker/src/blob_client.rs`, `crates/master/src/blob_store.rs`), bounded to 4096 MiB by
  default. Worker-to-worker fetch is SCALE-3, Planned in Phase 7.
- **Problem:** A model file sent to N workers leaves the master N times.
- **Do:** `oxideswarm llm pull <model> --workers <selector>` moves a model file as a blob. With SCALE-3
  the workers fetch from each other. A probe of memory and GPU memory (FEAT-9b) picks the largest listed
  model a worker can hold. R14 says whether the fetch is the slowest segment. Q44 made the path with no
  file on the target (LLM-12, LLM-13) the one to develop, so this item is P3.
- **Done when:** A 4 GiB model reaches N workers while the master sends each chunk once (the check of
  SCALE-3), with the time recorded.

### LLM-8: Batch inference

- **Evidence:** Design 0056 D5. No `llm` subcommand exists (`crates/cli/src/cli_app.rs`).
- **Problem:** Grading, labelling, embeddings and evaluation runs over many prompts have no command that
  keeps input order and survives a lost worker.
- **Do:** `oxideswarm llm batch --input <prompts.jsonl> --model <name>` splits the prompts into tasks on
  workers tagged with the model (LLM-1), retries each shard, and merges the replies in input order.
- **Done when:** 10,000 prompts complete on three workers, and stopping a worker in the middle loses no
  prompt and adds no duplicate.

### LLM-10: Usage records for tunnels

- **Evidence:** [Design 0061](design/0061-first-application-model-tunnel.md) D5. ENROLL-1 is Partial;
  machine keys exist (`crates/core/src/noise_auth.rs`, `crates/master/src/members.rs`). No tunnel exists
  to record (LLM-9).
- **Problem:** The master cannot say whose machine served whose client.
- **Do:** One record when a tunnel closes: tunnel id, service, worker id, the client's machine key, start
  and end times, bytes each way, and the reason. No content of the traffic. A bounded file on the master,
  read by `oxideswarm llm usage` and a dashboard view. Nothing sends it off the master (Q39).
- **Done when:** Each closed tunnel leaves one record that names the client's machine key and the worker,
  and holds no content.

### LLM-11: A balance per member, display only

- **Evidence:** Design 0061 D6. Q43 was closed as display only on 2026-11-19 by Q96
  ([design 0094](design/0094-road-to-a-shared-research-grid.md)); Q14 (credits, money or tokens) stays
  open in [ROADMAP.md](ROADMAP.md).
- **Problem:** Members who serve each other have no account of it.
- **Do:** A view over the records of LLM-10: what a member's machines served, less what its clients used.
  Each record credits one member and debits another by the same amount. The first version displays and
  refuses nobody. The unit waits for real usage records.
- **Done when:** The balances of all members sum to zero, and the view shows them.

## Phase 19: Stage 1 of the research grid, trusted circles and the first campaign

From [design 0094](design/0094-road-to-a-shared-research-grid.md) (Accepted, 2026-11-19). The owner's
ultimate goal is that the people who use OxideSwarm pool their machines to research one problem
together. Stage 1 is a circle of people who know each other, such as friends or a lab, who join one
cluster from several homes and complete a first campaign. Its exit check: about five owners and ten
machines complete one campaign, and every result is verified.

The items are outside the stop line of
[design 0088](design/0088-evaluation-of-2026-11-17-and-what-finished-means.md): its D1 puts ECO-3 and
Phase H outside, and the owner placed APP-4 and APP-5 there. Gate: implementation merges after the
stability release (Q80); docs-only and test-only work may merge before it, and so may the dry run of
APP-6, which builds nothing. Order: ECO-9 and NET-9 in parallel, then NET-10, then APP-6. The
recorded join from another network that APP-6 needs is part of ENROLL-1 (its "Done when", and
ENROLL-1d).

The owner decided Q94 to Q97 on 2026-11-19 at the recommended answers ("Approve as recommended"):

- **Q94:** the pilot runs an Anima Engine parameter sweep in deterministic CPU mode. The first Stage 2
  campaign is chosen after the pilot's record, by the rules of design 0094: independent tasks, results
  verified by a checksum or a cheap check, code and outputs publishable under design 0057, no personal
  data in the inputs.
- **Q95:** the owner and three to five people the owner already knows, with about ten machines on at
  least two home networks and at least two machines of each operating system and architecture in use.
- **Q96:** credits only display: not transferable, never spent or sold, with no cash value. It closes
  Q14 and Q43.
- **Q97:** Stage 1 runs in parallel with `0.5.0`, as one lane at most, with implementation merged after
  the stability release.

### ECO-9: Per-participant quotas: running tasks, slots and priority

- **Evidence:** Read on 2026-11-19 at `master` `f77eabd`. A member is one machine key (`MemberEntry`
  in `crates/core/src/noise_auth.rs`: id, name, key, roles and times), and nothing groups the
  machines of one person. Fair share is weighted round robin per submitter
  (`crates/master/src/fair_share.rs`). The submitter is a new id for every client connection
  (`SubmitterId::Client(Uuid::new_v4())` in `crates/master/src/server/client_and_members.rs`), and
  it is not persisted (`crates/master/src/queue.rs`). The queue and the journal do not record which
  member submitted a task; step 2 of revocation in design 0051 D5 needs it and is Planned
  (ENROLL-1c). The only caps are cluster-wide: `--max-queue-size` and `--max-active-mb`.
- **Problem:** In a circle one participant can fill every slot. A participant who runs one `submit`
  per task gets one fair share per process.
- **Do:**
  1. Write a design record. Add a participant label to each member, set when the invite is made or
     later by an admin, and show it in `members list`. Secret (v2) peers and the master's host count
     as the organiser.
  2. Record the submitting member of each task in the queue and the journal, as one change with
     step 2 of ENROLL-1c (a store format change that the owner approves there).
  3. Key the fair share on the participant, with a weight per participant.
  4. Add per-participant caps on running tasks, slots held and queued tasks. A task over a running or
     slot cap waits with a reason that `status` shows. A submission over the queued cap is refused
     with a typed error.
  5. State in `README.md` and `docs/SECURITY.md` that quotas share the grid between people who trust
     each other and are not a boundary against a hostile participant (design 0050 D6).
- **Done when:** Tests on a loopback cluster pass: a participant with a cap of two running tasks
  never has more than two running; under contention, a participant who submits through one
  connection and one who submits through twenty each get half the slots; a submission over the
  queued cap gets the typed error; the submitter and the caps survive a master restart with
  `--state-dir`. `members list` shows the label.

### NET-9: Contributor controls on each machine

- **Evidence:** Read on 2026-11-19 at `master` `f77eabd`. A worker has `--max-concurrency`,
  `--task-priority normal|below-normal|idle` (default `below-normal`) and `--isolation` (`WorkerArgs`
  in `crates/cli/src/cli_app.rs`). The host CPU threshold for new tasks is the master's
  `--max-host-cpu-pct` (default 85, `crates/master/src/scheduler.rs`). A worker on a laptop reports
  its battery (`spawn_mobile_poller` in `crates/worker/src/heartbeat.rs`), and the master's scheduler
  lowers its concurrency by battery tier (`calculate_effective_concurrency` in
  `crates/core/src/capabilities.rs`); the contributor cannot ask for no task on battery. The worker
  reads no network cost and has no schedule. The only local stop is ending the worker process, whose
  signal handler ends every task process tree (`terminate_all_task_process_trees` in
  `crates/worker/src/process_tree.rs`).
- **Problem:** In a circle the master belongs to the organiser. A contributor's limits must hold on
  the contributor's machine, whatever the master asks.
- **Do:** Write a design record. Then add these controls to the worker, set in the contributor's own
  configuration (flags, `RUSTY_GRID_*`, `[worker]` of the config file) and enforced by the worker:
  1. a host CPU threshold of the worker's own, above which it takes no new task;
  2. hours: a weekly schedule in local time, and a cap of task hours per day;
  3. no new task on battery;
  4. no new task on a metered network, where the operating system reports it (connection cost on
     Windows, the network path on macOS, NetworkManager on Linux); where it cannot tell, the worker
     says so at start;
  5. a local stop switch (for example `oxideswarm worker pause` and `resume`) that takes no new task
     and ends running tasks within 5 s, while the worker stays connected; the tasks go back with the
     refusal of [design 0090](design/0090-sandbox-base-refusal-hand-back.md) and run elsewhere
     without a retry charged;
  6. a log line that names the control holding a task back, and the controls in `README.md`.

  Opt-in per campaign, the policy of task classes and limits across several worker processes of one
  machine stay in NET-4. A rule for an idle screen stays in GREEN-1 of design 0056.
- **Done when:** Worker tests with an injected clock, battery probe and network-cost probe pass: no
  task starts outside the schedule, on battery, on a metered network or above the CPU threshold; a
  task assigned while the worker is paused is handed back; `pause` ends a running task within 5 s,
  and the task completes on another worker with its retry count unchanged. The record of APP-6 lists
  the controls each contributor set.

- **Status (2026-12-04, Implemented in `v0.4.7`):** [Design 0113](design/0113-contributor-controls.md) (#472), NET-9a (#478: pause/resume, 5 s uncharged hand-back, same-user local control channel `oxideswarm worker pause|resume|status|limits`, and master `state:paused` hold-back), NET-9b (#481: `--local-max-cpu-pct`, `--hours`, `--max-task-hours-per-day`, `--no-tasks-on-battery`, `--no-tasks-on-metered`, `--no-gpu-tasks`, `--hold-ends-tasks`), and the runbook `docs/guides/contributor-controls.md` (#523) all merged and shipped in `v0.4.7`.

### TRAY-1 to TRAY-4: A tray app for contributors

- **Evidence:** Friend trial of 2026-11-26: kits made with `--no-autostart` needed someone to find the install
  folder and start the worker after every restart; with start at logon, the worker runs with no window, and the
  person at the machine cannot see it, pause it, or keep it out of a game except through Task Manager or by
  uninstalling. GPU tasks run inside the worker and do not yield.
- **Do:** [Design 0112](design/0112-tray-app-for-contributors.md): TRAY-1 a tray app (Windows notification area,
  macOS menu bar, Linux tray) that starts and watches the worker, shows connected / idle / busy / paused, and
  offers Pause, Resume, the NET-9 limits, logs and Quit over a same-user local control channel; TRAY-2 first-run
  join and verified updates; TRAY-3 the tray in the USB kit and installers with start at logon by default and
  `--no-tray`; TRAY-4 pause while a full-screen program runs, and GPU on/off.
- **Done when:** Test plan T1 to T4 of design 0112 pass or are recorded.
- **Status (2026-12-06):** Design 0112 merged (#469). `TRAY-1` and `TRAY-4` are **Partial (`In`)** after #494 (Windows/Linux tray controls, supervisor, Windows fullscreen guard) and #535 (macOS menu-bar tray app, macOS fullscreen guard, and `launchd` logon agent management; Linux fullscreen detection, GPU toggle, and `BUG-49` #592 remain). `TRAY-3` is **Partial (`In`)** for macOS `launchd` agent management landed in #535 (USB kit/installer tray registration, Linux XDG autostart, and `--no-tray` remain). `TRAY-2` (first-run join from token/invite/USB kit and verified updates) is `Planned | In` with #594 open (`[C]`). `BUG-51` (Windows Kill-on-Close Job Object & backend panic surfacing) is **Implemented** (#587).
- **Status (2026-12-12):** By Q116 `TRAY-1` to `TRAY-4` are `Out` of the finish line of design 0088 (still Partial); `BUG-49` is Implemented (#592).
### NET-10: Contribution credits per participant, display only

- **Evidence:** Read on 2026-11-19 at `master` `f77eabd`. A task result carries the worker id and the
  run time (`worker_id` and `execution_time_ms` of `TaskResult` in `crates/core/src/task.rs`).
  `members.json` maps each worker id to the member that owns it (`worker_owners` of `MembersFile` in
  `crates/master/src/members.rs`). The master evicts finished tasks beyond `--max-retained-tasks` and
  `--max-retained-mb`, so the task table cannot be the account. No credit or usage record exists.
  [Design 0061](design/0061-first-application-model-tunnel.md) proposes usage records and a balance
  per member for model tunnels (LLM-10, LLM-11), display only by the recommendation of Q43.
- **Problem:** A participant cannot see what their machines gave to the circle or what their tasks
  took from it.
- **Do:** Write a design record. Then:
  1. Keep a bounded, append-only ledger on the master, in `--state-dir` when it is set and in memory
     otherwise. For each finished task it holds the participant whose machine ran it, the participant
     who submitted it, the run time, the cores and GPU the task reserved, the exit code and the time.
     Each entry credits one participant and debits another by the same amount (design 0054 D6). It
     has the format of the usage records of LLM-10; the item that lands first defines it.
  2. Show per participant the tasks and core-seconds contributed and used, over the last day, the
     last week and all time, in `members list`, its `--json` and the dashboard.
  3. Keep credits display only: no rule reads them, they cannot move between participants, and they
     have no cash value (Q96). Nothing sends them off the master (Q39).
- **Done when:** On a loopback cluster with two participants, the core-seconds each contributed and
  used match the run times of their tasks, contributed minus used sums to zero over all
  participants, the numbers survive a master restart with `--state-dir`, and the ledger stays within
  its bound.

### APP-6: Pilot campaign: an Anima Engine sweep on several owners' machines, every result verified

- **Evidence:** Design 0094 D4. APP-4 is Partial: the Anima Engine runner builds on Windows x86_64
  and macOS arm64, and one trial gives the same checksum on repeat runs of one system and different
  checksums on the two systems (design 0089 D6). `submit --verify <N>` runs N replicas on the first
  worker's operating system and architecture and compares the outputs by BLAKE3 (VERIFY-1, VERIFY-2,
  `crates/cli/src/verify.rs`). BENCH-3 ran a sweep on two machines of one owner. No run has had
  machines of more than one owner, and no join from another network is recorded (ENROLL-1).
- **Problem:** Nothing shows that a group of people can complete a campaign together, or what stops
  them.
- **Do:**
  1. Before the run, commit the campaign sheet under `benchmarks/campaigns/<date>-pilot/`: the
     workload (the runner at a fixed Anima Engine commit and its hash, deterministic mode,
     `ANIMA_USE_GPU=0`), the input set (the manifest and the grid of seeds and parameters), the
     verification rule (`submit --verify 1` with the trial's `checksums.sha256` as `--verify-file`),
     what the results are and who sees them, the controls each contributor is asked to set, and the
     participants by label (Q95). Never stage `.env` (design 0089).
  2. Dry run, which builds nothing and may come before NET-9 and NET-10: two or three participants
     on a released `0.4.x`, joined by invite with the role `worker`; the organiser is the only
     `client`.
  3. The pilot: about five participants and ten machines on at least two networks, with at least two
     machines of each operating system and architecture in use. Each worker runs `--isolation fs+net`
     where the runner works under it, `fs` otherwise, with the controls of NET-9; the master shows
     the credits of NET-10.
  4. The organiser runs the sweep with a driver over `submit --json --verify 1`. A mismatch is run
     again, and its cause is recorded.
- **Done when:** A record under `benchmarks/campaigns/` gives, per participant label and without
  names, host names or addresses: the machines with system and cores, the network and link kind
  (`doctor` check C7), the hours online, the tasks run, the credits shown and the controls set; the
  verification result of every task, with each mismatch explained; and what each participant found
  hard. It is the exit check of Stage 1 in design 0094.
- **Partial (2026-11-19, pull request 376, merged; item stays `Planned`):** Steps 1 and 4 done: committed
  the campaign sheet and one-page participant guide (`benchmarks/campaigns/2026-11-pilot/README.md`), the
  200-unit deterministic CPU manifest (`benchmarks/campaigns/2026-11-pilot/manifest.json`, noting the
  Anima Engine runner blocker and switching `--verify-file` to deterministic `out/smoke/verify_checksums.txt`),
  `dry_run_manifest.json` + `standin_workload.py` for step 2 on `0.4.4`, the standard-library Python driver
  (`benchmarks/campaigns/driver.py`), and `tests/test_campaign_driver.py` (wired in
  `.github/workflows/ci.yml`), verified against a fake `oxideswarm` and on a 2-worker local loopback
  cluster on `dry_run_manifest.json`. Steps 2 (dry run) and 3 (pilot run, blocked on the Anima Engine
  runner update as well as `NET-9` and `NET-10`) remain **Planned**.
- **Partial, runner ready (2026-11-19, pull request 383, open; item stays `Planned`):** the runner is ready (Anima Engine pull
  request 167, merge commit `963f436e` on `feat/ecological-selection`): `run_esel1_experiment --trial`
  takes the seed and the four grid parameters, stages no files, and writes a deterministic
  `out/trial/verify_checksums.txt`. The sheet and `manifest.json` pin that commit with `runner_ready: true`
  and `--verify-file out/trial/verify_checksums.txt`; the organiser fills in the per-system runner hashes
  before the dry run. The owner allowed this pilot on invited participants' machines as an exception to
  Anima Engine's rule `QĐ-OXS` (2026-11-19). `driver.py` stages a `windows/...` runner as
  `run_esel1_experiment.exe`. Steps 2 and 3 remain **Planned** (step 3 waits for `NET-9` and `NET-10`).

### PWR-1: Cross-platform sleep simulation harness and mid-task E2E tests

- **Evidence:** Observed on 2026-12-06 (`16:38Z -> 16:43Z`, `318 s`) on a Windows 11 laptop (`dell-w1`, `0.4.8 @ 93664f53`) entering Modern Standby (`Kernel-Power 506/507`) mid-task: worker reconnected in `2.6 s` with the same PID, but task `d7dace4c` failed terminally (`Exit Code: 1`, `4 ms`) from `BUG-53`. Agents and CI cannot put hosts to sleep (Rule `O-R5`).
- **Problem:** No automated test freezes both a worker and its task process tree while black-holing the TCP link (no FIN/RST) to verify exact-once task completion across `30 s` and `5 min` sleeps.
- **Do:** Follow D2 of [design 0121](design/0121-worker-sleep-resilience.md): build `BlackHoleTcpProxy` + `ProcessTreeFreezer` (Unix `SIGSTOP`/`SIGCONT`, Windows thread/process suspend, RAII thaw on drop) and add mid-task freeze E2E tests in `tests/worker_sleep_resilience_e2e.rs`.
- **Done when:** E2E tests verify exact-once completion, zero terminal failure, zero duplicate results accepted, and clean same-PID/UUID worker rejoin without restart on Linux, macOS, and Windows CI.

### PWR-2: Worker wake detection (`SystemTime` vs `Instant`)

- **Evidence:** `IoClock` (`crates/worker/src/heartbeat.rs:225`) uses `std::time::Instant`, which does not advance during system sleep on macOS (`CLOCK_UPTIME_RAW`) and Linux (`CLOCK_MONOTONIC`).
- **Problem:** After waking from sleep on macOS or Linux, a worker trusts a dead socket until `dead_after` (`4 × heartbeat_interval`) or TCP keepalive fires and grants an unadjusted `session_resume` grace window.
- **Do:** Follow D3 of [design 0121](design/0121-worker-sleep-resilience.md): add `WakeDetector` comparing `SystemTime` against `Instant` on every watchdog/heartbeat tick; on a jump `> 2 × heartbeat_interval`, drop the stale connection, adjust resume grace by the jump, reconnect without backoff, and log the wake jump with the next `Register` (no wire change).
- **Done when:** Deterministic fake-clock unit tests and session reconnect tests pass across all three OSes.

### PWR-3: OS pre-sleep notice (Windows, macOS, Linux)

- **Evidence:** Desktop workers ignore OS suspend signals (`PowerRegisterSuspendResumeNotification` on Windows, `IORegisterForSystemPower` on macOS, logind `PrepareForSleep` on Linux), forcing the master to wait for heartbeat timeout before requeuing work and skipping `drain_active_tasks_for_shutdown` (`crates/worker/src/client/tasks.rs:1223`).
- **Problem:** A sleeping laptop disappears silently instead of flushing checkpoints and sending the existing `WorkerMessage::Disconnecting { reason: "system sleep" }`.
- **Do:** Follow D4 of [design 0121](design/0121-worker-sleep-resilience.md): add `crates/worker/src/power.rs` with unprivileged Windows, macOS, and Linux suspend/resume listeners, `<= 3 s` bounded pre-sleep task drain + `Disconnecting { reason: "system sleep" }` (no wire change), sleep reconnect pause, and immediate reconnect on wake.
- **Done when:** Synthetic power-event session tests and unprivileged OS listener register/drop smoke tests pass on Windows (`agent-win`), macOS (`agent-mac-ag`), and Linux with zero elevation and zero power-setting mutations.

### PWR-4: Keep awake while working (`Q115` decided 2026-12-07)

- **Evidence:** Contributor laptops on AC power still enter idle sleep mid-task because the worker holds no OS idle-sleep assertion while `active_tasks > 0`.
- **Problem:** Long builds or sweeps are interrupted by idle sleep even when the laptop is plugged in, while keep-awake must never block lid-close/user sleep or drain battery.
- **Do:** Follow D5 of [design 0121](design/0121-worker-sleep-resilience.md) per owner decision `Q115` (2026-12-07): keep awake only while a task runs and only on mains power, never on battery, never blocking lid-close or explicit user sleep, with a tray toggle `"Keep awake while working"` (default **on**).
- **Done when:** OS idle-sleep assertions (`SetThreadExecutionState` without `ES_DISPLAY_REQUIRED`, `IOPMAssertionCreateWithName`, logind `Inhibit("idle")`) acquire only while `active_tasks > 0` on mains power and release on idle/battery/exit, and unit tests + tray toggle pass.

## Status log

Add one dated line per finished item, newest last.

- 2026-11-01: Backlog written from a code audit and the runs in the test baseline.
- 2026-11-01: INT-1 completed; pull request 3 (`b76d85b`) and pull request 4 (`c92d1dd`) merged and `master` CI run `41276400780` passed.
- 2026-11-01: INT-2 completed; closed pull requests 1 and 2, deleted merged remote branches, and copied PR 2 CI details into TEST-6 (`origin/claude/trusting-wing-d9a27c` kept until TEST-6).
- 2026-11-01: INT-3 completed; rebased `d0dddb8` (cluster auth v2 and record-layer hardening) onto `master` and verified all gates plus `tests/cluster_record_layer_e2e.rs`.
- 2026-11-01: INT-4 completed; rebased `fae2622` (content-addressed data plane, design 0006) onto `master` after `INT-3` and verified all gates plus `tests/blob_transfer_e2e.rs`.
- 2026-11-01: INT-4 reopened. Pull request 6 is open at `e1215ee`, and `clippy (windows-latest)` fails. INT-5 holds the review findings to fix before the merge, and BUG-5 holds the smaller ones.
- 2026-11-01: `agent_bridge.py watch` gained once-only delivery and a Claude Code wake (design 0007),
  which also fixed the `--auto-pull` part of BRIDGE-1. This needs no backlog item of its own.
- 2026-11-01: INT-5 completed; implemented F1 to F6 on `int-4-content-addressed-data-plane` (Windows clippy, symlinked output parent rejection, output blob pin retention on Master, immediate output file pinning in worker cache, bounded in-flight blob requests per session, and protocol version 2 enforcement).
- 2026-11-03: DOC-2 completed; removed unbacked throughput, scaling, and working-set RAM figures from `README.md` and `windows/README.md`.
- 2026-11-04: DOC-1 completed; mapped all status cells in `README.md`, `PROJECT.md`, and `ANDROID_ARCHITECTURE.md` to the fixed vocabulary (`Implemented`, `Partial`, `Planned`, `Design only`), corrected false claims across `README.md`, `PROJECT.md`, `CLAUDE.md`, `DEPLOYMENT.md`, `ANDROID_ARCHITECTURE.md`, `docs/SECURITY.md`, `docs/design/0002-mobile-coordination.md`, and `packaging/android/README.md` (intentionally keeping MCP `cancel` in `README.md:94,116` because `mcp.rs:592` implements it, and keeping `--mapper` / `--reducer` script shipping in `README.md:78` because `cli_app.rs:822-828` implements it), added a dated per-platform verification table backed by recorded runs, and restored the `Exactly-once execution` (`Planned`) limitation row in `README.md`.
- 2026-11-04: The Unix default sandbox base became `<temp>/rusty_grid-<euid>/sandboxes`. The worker now refuses
  a `rusty_grid-<euid>` that another local user could change (work item SEC-8 of design 0021).
- 2026-11-04: REL-3 completed on branch `win/rel-3-repo-hygiene`; added `test_reports/` and `**/jniLibs/**/*.so` to `.gitignore` with a regression check in `tests/test_launcher_scripts.py`.
- 2026-11-04: DOC-5 completed on branch `win/doc-5-3d-subsystem`; added `docs/design/0023-generative-3d-and-autorig-subsystem.md`, documented `gen3d`, `autorig`, and `engines/` (including `3D-2` and `3D-3` limits) in `README.md` and `CLAUDE.md`, and updated the macOS, Windows, and Android Termux worker installers to deploy `engines/` and set `OXIDESWARM_GEN3D_SCRIPT`.
- 2026-11-07: Index synced with the pull requests merged up to `5c518b5`.
  These items are now Implemented (date of the first merge, pull requests):
  - INT-4: 2026-11-01, pull request 6.
  - REL-1: 2026-11-01, pull requests 8, 82.
  - SEC-1: 2026-11-01, pull request 11.
  - SEC-7: 2026-11-01, pull request 12.
  - SEC-3: 2026-11-01, pull request 13.
  - SEC-4: 2026-11-01, pull request 14.
  - SEC-2: 2026-11-01, pull request 15.
  - BUG-1: 2026-11-01, pull request 16.
  - SEC-5: 2026-11-02, pull request 17.
  - BUG-4: 2026-11-02, pull request 18.
  - BUG-2: 2026-11-02, pull request 20.
  - BUG-5: 2026-11-02, pull request 26.
  - DOC-7: 2026-11-02, pull request 32.
  - MR-1: 2026-11-02, pull request 33.
  - TEST-5: 2026-11-03, pull request 19.
  - BUG-3: 2026-11-03, pull requests 21, 44.
  - 3D-1: 2026-11-03, pull requests 22, 46.
  - SEC-6: 2026-11-03, pull request 25.
  - CLI-1: 2026-11-03, pull requests 30, 47.
  - MCP-1: 2026-11-03, pull requests 31, 41.
  - SCHED-1: 2026-11-03, pull requests 34, 38.
  - TEST-3: 2026-11-03, pull request 39.
  - TEST-1: 2026-11-03, pull request 51.
  - TEST-7: 2026-11-03, pull requests 55, 66.
  - DOC-6: 2026-11-03, pull request 56.
  - MCP-2: 2026-11-04, pull request 62.
  - DOC-3: 2026-11-04, pull request 68.
  - DOC-4: 2026-11-04, pull request 69.
  - REL-2: 2026-11-04, pull request 74.
  - REL-5: 2026-11-04, pull request 75.
  - TEST-2: 2026-11-04, pull request 76.
  - BRIDGE-1: 2026-11-04, pull request 77.
  - SCHED-2: 2026-11-04, pull request 78.
  - FEAT-6: 2026-11-04, pull request 81.
  - MESH-1: 2026-11-07, pull request 94.
  - MCP-3: 2026-11-07, pull request 97.
  - MOB-1: 2026-11-07, pull request 98.
  - MOB-2: 2026-11-07, pull request 99.
- 2026-11-07: These items are Partial:
  - TEST-4: pull request 29 fixed the six named tests. No run of the full suite with a dummy
    `cluster.secret` in `HOME` has been recorded.
  - TEST-6: every job exists and passed on `master` in run 41798333188 (`d021094`). The
    `workspace-test` job still has `continue-on-error: true`, and `master` has no required checks.
  - FEAT-8: pull request 40 pins the bincode layout of every message in
    `crates/core/src/wire_layout_tests.rs`. Nothing forces a protocol version bump yet, and
    `ClientMessage` has no version.
- 2026-11-07: Planned items with an open pull request: SCHED-3 (96) and MODE-1 (92).
- 2026-11-07: Items found after the audit have no section in this file: BUG-6 to BUG-17, TEST-8
  to TEST-16, SEC-8, BRIDGE-2 and BRIDGE-3. Each has a merged pull request except TEST-16
  (pull request 95, open).
- 2026-11-08: Index synced with `master` `5df82df`.
  - SCHED-3 is Implemented: 2026-11-07, pull requests 96, 107.
  - TEST-16 merged on 2026-11-07 in pull request 95. Its follow-up TEST-16b is pull request 109,
    open.
  - Open pull requests: MODE-1 (92), MOB-3 (108), FEAT-8 (110).
  - FEAT-4: design 0039 (pull request 105) is Accepted and builds nothing yet. The draft design
    0042 (pull request 111) was not taken.
- 2026-11-08: The roadmap (`ROADMAP.md`) sets the order after this backlog. Its decision Q2 freezes
  3D-2 and 3D-3. Its decision Q3 drops the grid features of MESH-3, and keeps only the removal of
  the hub-local file fallback in `parse_binary_data`. These items stay Planned.
- 2026-11-08: TEST-4 is Implemented: pull requests 29, 112. At `master` `9ed146e` on macOS,
  `cargo test --workspace --locked --no-fail-fast` gave the same result with an empty temporary
  `HOME` and with a dummy `cluster.secret` in it: 1700 passed, 0 failed and 4 ignored in 124 test
  binaries. Neither run wrote anything else under `HOME/.oxideswarm`. Pull request 112 records the
  same check at `5b16f55` in `README.md`.
- 2026-11-08: Four items are Implemented. Each "Done when" was checked at `master` `553b53e`.
  - MODE-1 (pull request 92): `crates/core` has no `Command::new("cargo")`, no source in `crates/`
    prints `OPTIMAL`, and the engine is in `crates/cli/src/mode_cli.rs`.
  - MOB-3 (pull request 108): `tests/mobile_coordination_test.rs` and the queue unit tests assert
    `failover_count` 0 after repeated evacuations.
  - FEAT-8 (pull requests 40, 110, 120): the CI step "verify wire_layout.txt version bump against
    baseline" fails a layout change without a version bump. Design 0040 records the version refusal
    and, in D4, the plan to leave `bincode` 1.x.
  - TEST-6 (pull requests 67, 124): `ci.yml` has no `continue-on-error`. The 21 required checks on
    `master` are every check of the `553b53e` run, and all passed. The one exception is
    "p2p wan relay (ignored)", which runs only on a schedule or by hand and so cannot be required.
- 2026-11-08: FEAT-11 is Implemented: design 0044 (pull request 118) and its four parts, pull
  requests 125, 126, 127 and 131. Checked at `master` `b03172a`:
  - `dashboard/index.html`, `shaders/hash.wgsl`, `DashboardState`, `prepare_spec`,
    `probe_physical_adapter` and the `service` JNI exports are gone from `crates/`.
  - `auto_rig_mesh_async` has a production caller in `crates/worker/src/runner.rs`.
    `crates/core/src/arbitrage.rs` keeps 181 lines, and `MasterLeaseTicket` is used by
    `protocol.rs` and by `reject_master_role_claim` in `crates/master/src/server.rs`.
  - `handle_connection` and `handle_multiplexed_connection` in `server.rs` both call
    `WorkerSession::run_connection` (`crates/master/src/session.rs`).
  - Leftover sandboxes are swept at start-up (pull request 126).
  - `compute_intensity` (design 0044 D1.5): marked `#[deprecated]` without a wire break in `F11-a`
    (pull request 125) and removed from `TaskSpec::GpuCompute`, `HumanTaskSpec::GpuCompute`, and
    `BinaryTaskSpec::GpuCompute` at the protocol version `3 -> 4` bump in `FEAT-1` (`F1-b` wire,
    pull request 141, design 0046).
- 2026-11-08: FEAT-2 is Implemented: pull request 123, design 0031. Checked at `master` `6723945`:
  `test_sigkill_of_the_worker_kills_its_child_grandchild_and_setsid_descendants_within_five_seconds`
  in `tests/cli_worker_signals_e2e.rs` starts the real worker, sends `kill -9`, and asserts that a
  child, a grandchild and a `setsid()` descendant are dead within 5 s. It is compiled on Unix only,
  so CI runs it on Linux and macOS. `run_chaos_test.sh` fails when the killed worker's sandbox
  writes a `done:` line. Android is covered by the design, not by a test.
- 2026-11-08: MESH-3 is Partial: pull request 114 removed the hub-local file fallback from
  `parse_binary_data`, and pull request 132 refuses a string that is neither base64 nor hex.
  Decision Q3 of `ROADMAP.md` drops the rest of the item (a bridge to a running master, placement,
  files, outputs, result and cancel), so no further work is planned on it.
- 2026-11-08: FEAT-1 is Partial. Of the work items in design 0046, the wire layer (`F1-b wire`,
  pull request 141) is merged: protocol version 4, `WorkerMessage::ResumeSession`, and the
  `SESSION_RESUME` bit, which is not advertised yet. The task store (`crates/master/src/store.rs`,
  pull request 129) is merged but not used by the master yet. `F1-a` (replay at start), the
  master's adoption of resumed tasks and `F1-c` are Planned. The review on pull request 129 lists
  four store findings that `F1-a` should settle before the store goes live: a lost unsynced frame
  before a surviving one stops `open`; any compaction error blocks every later write; a state
  directory open to others is tightened instead of refused, and symbolic links in it are followed;
  a missing journal next to a later-generation snapshot is recreated without a warning.
- 2026-11-08: FEAT-3 is Partial: pull request 133 built `FEAT-3a` of design 0033, the core and
  macOS (`--isolation off|fs|fs+net`, the `iso:` tag, `require:iso=`, `doctor` reporting and a
  `sandbox-exec` profile). On macOS a confined task cannot read the home, the per-user temp and
  cache directories, the cluster secret file or the config file in use, and under `fs+net` it has
  no network. `FEAT-3b` (Linux) and `FEAT-3c` (Windows) are Planned, so on those systems a task can
  still read `cluster.secret`.
- 2026-11-08: Added CACHE-1, REAPI-1, JOIN-1, LINK-1 and BENCH-1 as Planned, from the research
  recorded in [ROADMAP.md](ROADMAP.md) (decision Q7). Their evidence was read at `master` `fec164e`.
- 2026-11-08: REL-4 implemented in pull request 155: `.github/workflows/release.yml` builds archives for Linux, macOS (arm64, x86_64) and Windows, with and without `gpu-wgpu`, and `SHA256SUMS`; a `v*` tag creates the release, a pull request only uploads artifacts. No tag exists yet: the owner cuts the first one. Crates have `publish = false`, `authors` match the licence and `README.md` has an Install section.
- 2026-11-09: LINK-1 is Partial: steps 1 and 2 are in pull request 159. `doctor` has a `LINK` column, check C7 (warning for a relayed worker) and check C8 (an 8 MiB blob to each worker, MB/s, `--skip-throughput`). Steps 3 (relay URL option) and 4 (guide) are Planned; they touch `server.rs` and the worker client.
- 2026-11-09: BENCH-1 is Partial: (a) and (b) are in pull request 162 with `benchmarks/grid/bench_grid.py` and a dated record from one Mac (loaded, noted in the record). (c), the two-machine `cargo test` offload, waits for WS-7.
- 2026-11-09: FEAT-1 is Implemented: pull requests 129 (the store), 141 (wire layer), 147 (`F1-a`:
  `--state-dir` and replay at start), 158 (`F1-b` master adoption and `F1-c` worker session resume)
  and 167 (follow-ups: BLAKE3 `result_ack_token`, a session-keyed connected tracker, a SIGKILL test
  with the CLI binary), design 0046 (pull request 122, status Implemented). The "Done when" test is
  `tests/master_restart_recovery.rs`. The four store findings that the 2026-11-08 FEAT-1 entry lists were not
  re-checked for this change.
- 2026-11-09: FEAT-3 stays Partial: `FEAT-3b` (Linux: Landlock, seccomp and namespaces, design 0033)
  is merged in pull request 150 next to macOS (pull request 133). `FEAT-3c` (Windows) is open as
  pull request 152, so on Windows a task can still read `cluster.secret`.
- 2026-11-09: FEAT-4 is Partial. Merged from design 0039: W1 (pull request 157: `Task::workspace`,
  `Hello` probe, protocol version 6), W4 (156: source selection with `.gitignore` and limits), W2a
  (164: the worker's workspace store, not wired into the runner yet), W3 (166: required feature,
  affinity, one task per workspace), W9 (160: parallel blob uploads) and W8 (165: tool probes,
  `require:tool=`). Open: W2b (runner and client wiring, `--workspaces`), W5 (`submit --workspace`
  and the MCP field, pull request 168, open), W6 (end-to-end test), W7 (P2P for clients) and W10
  (guide and live record). No workspace task can run end to end yet.
- 2026-11-09: FEAT-10 is Implemented: pull request 165. A `RustCompilation` task with a
  `Cargo.toml` runs `cargo build --offline` and returns the binary; `submit --type compile --source`
  and the MCP `type: "compile"` send the crate; workers advertise `tool:cargo`, `tool:rustc`,
  `tool:git` and a task can name `require:tool=`. The runner test
  `test_rust_compilation_with_cargo_toml_runs_cargo_build_offline` builds a crate with a local path
  dependency and checks the binary in the outputs. No run on a second machine is recorded.
- 2026-11-09: JOIN-1 stays Partial and is now merged: pull request 163 adds `oxideswarm secret
  join-token` and `oxideswarm join` (design 0048) with `tests/cli_join_e2e.rs`. Step 4, the QR code
  for the Android app, waits for AND-1.
- 2026-11-09: SEC-9 (pull request 154, design 0047) and TEST-19 (pull request 161) were already
  Implemented in the Index; this log records them. REL-4, LINK-1 and BENCH-1 rows no longer say
  "(open)" because their pull requests 155, 159 and 162 are merged.
- 2026-11-09: LINK-1 steps 3 and 4 are done on branch `claude/link-1-relay`: `--relay-url <URL>`,
  `RUSTY_GRID_RELAY_URL`, and `relay_url` in `[master]`, `[worker]`, and `[client]` / `[submit]` /
  `[status]` select `iroh::RelayMode::Custom` on `presets::Minimal` with `https://` and credential
  validation ([design 0049](design/0049-custom-relay.md)), and
  [docs/guides/self-hosted-relay.md](guides/self-hosted-relay.md) documents running `iroh-relay`.
  LINK-1 stays Partial until a live run through a self-hosted relay is recorded by the owner.
- 2026-11-09: Phases 7 and 8 added with SCALE-1 to SCALE-6 and ECO-1 to ECO-8, all Planned, from
  Phases F and G of [ROADMAP.md](ROADMAP.md) and [design 0050](design/0050-scale-out-architecture.md).
  ECO-2 is CACHE-1 under its Phase G name, ECO-1 extends REAPI-1 with the `Execution` service, and
  SCALE-4 supersedes the "Design only" note of FEAT-6, which stays Implemented as the refusal. The
  Index counts changed from 12 to 26 Planned.
- 2026-11-09: FEAT-3 is Implemented: Windows isolation merged in pull request 152, and its "Done when"
  passes in CI on macOS, Linux and Windows. `cargo` inside the Windows AppContainer is split off as
  FEAT-3d (Planned). FEAT-4 is Implemented: on 2026-11-09 a coding-agent call over MCP on a Mac ran
  `cargo test -p rusty_grid_core --lib` on a Windows worker at a commit that machine did not have,
  and the second run reused `target/` (6.6 s against 207.4 s; record in
  [guides/offload-cargo-test.md](guides/offload-cargo-test.md#recorded-two-machine-run)). BENCH-1
  gained the dated (c) record; it stays Partial until the script is run on Linux and Windows.
  JOIN-1 was checked live on Windows (`join` exit 0, 8 doctor checks passed) and stays Partial for
  the QR code step. The Index counts are now 61 Implemented, 4 Partial and 27 Planned.
- 2026-11-09: Phase 6b added after decision Q13 (ecosystem model A): ENROLL-1 (design 0051),
  JOIN-2 (design 0052) and USB-1 (design 0053), all Planned. The Index counts are now 61
  Implemented, 4 Partial and 30 Planned.
- 2026-11-09: USB-1 is Partial. Kit format v0 is in `packaging/usb/`: `make_kit.sh`, and installers
  and uninstallers for macOS, Windows and Linux that carry a join token. It was tested from a stick
  on macOS and on Windows 11 against a demo cluster. `usb create`, with an invite encrypted by a
  passphrase, still waits for ENROLL-1b. The Index counts are now 61 Implemented, 5 Partial and
  29 Planned.
- 2026-11-09: Added and implemented TEST-20 (pull request 181): fixed the Windows
  `m4_challenger_2_stress` failover timeouts by checking `cancel_rx` before sandbox creation and
  before process spawn, raising `MIN_LIVE_KILL_AGE` in `process_tree.rs` from 80 ms to 250 ms (and
  honouring it in `TreeInner::drop`), and setting `.with_ram_mb(4096)` in
  `WorkerClient::for_testing` and `spawn_test_worker`. `m4_challenger_2_stress` passed 20/20
  locally inside `Global\OxideSwarmFullSuite`. The Index counts are now 62 Implemented, 5 Partial
  and 29 Planned.
- 2026-11-10: BENCH-1 is Implemented. Its "Done when" passes:
  - `benchmarks/grid/bench_grid.py` ran on macOS (pull request 162), Windows (187) and Linux (189,
    arm64 in a Docker Desktop VM, labelled as such);
  - (c) is recorded on two machines (pull request 175 and the live run of 2026-11-09);
  - `README.md` links the page.

  The Index counts are now 63 Implemented, 4 Partial and 29 Planned.
- 2026-11-10: Phase 9 added with NET-1 to NET-8, all Planned, from Phase H of the roadmap and design
  0054 (Draft): the owner's long-term goal of an open compute network. The Index counts are now
  63 Implemented, 4 Partial and 37 Planned.
- 2026-11-10: Implemented FEAT-3d (pull request 183, open): enabled `cargo build --offline` and
  `--workspaces` under `--isolation fs|fs+net` on non-elevated Windows workers without Object
  Manager DACL edits (`get_or_init_worker_lua_token` using `CreateRestrictedToken` with `LUA_TOKEN`
  + `CreateProcessAsUserW`, per-attempt AppContainer SID `oxideswarm.task.<worker8>.<run_token>` on
  `<ws>/tree` and `<ws>/tmp`, default `%TEMP%\rusty_grid\sandboxes` accepted under `host.user_home`
  in `validate_sandbox_base_safe`, and a startup `WARN` + `tool:cargo` tag removal when a Windows
  worker runs elevated with isolation). Verified in CI run `42678349017` across all 22 jobs and
  locally on Windows 11. The Index counts are now 64 Implemented, 4 Partial and 36 Planned.
- 2026-11-10: Added and implemented TEST-22 (pull request 200, open): updated `contains_standalone_number` in
  `tests/workflow_modes_test.rs` so UUIDv4 hex groups (`-4090-`, `4090a...`) and JSON/unit-labelled
  numeric measurements (`: 4090`, `4090 ms`, `4090 MB`) in `research_report.json` are not mistaken
  for an invented RTX 4090 GPU model name. The Index counts are now 65 Implemented, 4 Partial and 36 Planned.
- 2026-11-10: Added and implemented TEST-21 (pull request 198, open): fixed the Windows CI flakes in
  `tests/m6_challenger_1_stress.rs` and `crates/agent_mesh/tests/test_sec6_mesh_sandbox.rs` by
  delegating Windows task process termination on drop to `ProcessTree` (`#[cfg(not(windows))]
  cmd.kill_on_drop(true)` in `runner.rs` with leader-PID fallback in `ProcessTree::drop`) so
  `tokio::process::Child::drop` does not call `TerminateProcess` synchronously ahead of
  `MIN_LIVE_KILL_AGE`, keeping `shutdown_tx` alive across `ChallengerTestCluster::abort_worker`,
  aborting the actual assigned worker (`info.assigned_worker_id`) with `SINGLE_TASK_TIMEOUT` in
  `test_adversarial_unexpected_tcp_eof_during_active_task_execution`, summing numbers in pure POSIX
  shell before `sleep` in `test_adversarial_mapreduce_worker_drop_during_reduce_phase`, and retrying
  transient socket buffer/port exhaustion (`WSAENOBUFS` `10055`, `WSAEADDRINUSE` `10048`) in
  `AgentMeshClient::connect` and `AgentMeshHub::start`. `m6_challenger_1_stress` passed 20/20
  locally inside `Global\OxideSwarmFullSuite`. The Index counts are now 66 Implemented, 4 Partial and 36 Planned.
- 2026-11-10: Added and implemented DOC-8 (pull request 196, open): updated `CLAUDE.md` and
  `docs/SECURITY.md` to match `crates/worker/src/isolation.rs` after pull request 152 (`FEAT-3c`),
  recording that `--isolation fs|fs+net` confines tasks on macOS (`sandbox-exec`), Linux (Landlock,
  seccomp, namespaces) and Windows (per-task AppContainer + NTFS DACLs + private Desktop), that
  `cargo` under the Windows AppContainer is `Planned` as `FEAT-3d`, and that a Windows worker
  refuses `--workspaces` with `--isolation fs|fs+net`. The Index counts are now 67 Implemented, 4 Partial and 36 Planned.
- 2026-11-10: Added and implemented LOG-1 (pull request 194, open): client P2P endpoints in
  `crates/core/src/transport.rs` and `crates/cli/src/blobs.rs` now close gracefully before process
  exit (with `drain_pending_p2p_client_closes` awaited before `run_doctor`, `McpState::close` and
  `run_cli_with` return), and `run_cli_with` routes all tracing of client commands (`submit`,
  `status`, `result`, `cancel`, `workers`, `workspaces`, `mapreduce`, `doctor`, `join`, `secret`,
  `mcp`) to `stderr` so `iroh` `INFO` lines never land on `stdout` ahead of `--json` output. The
  Index counts are now 68 Implemented, 4 Partial and 36 Planned.
- 2026-11-10: Added and implemented USB-2 and BUG-18 ([design 0055](design/0055-usb-kit-windows-isolation.md), open):
  `windows::acl_grant_manifest_path` and `windows/revoke-isolation-acls.ps1` now honour
  `OXIDESWARM_HOME` (`RUSTY_GRID_ACL_GRANT_LOG > <OXIDESWARM_HOME>/windows_acl_grants.txt > ~/.oxideswarm/windows_acl_grants.txt`);
  `packaging/usb/make_kit.sh` accepts `--isolation off|fs` and ships `revoke-isolation-acls.ps1`;
  `packaging/usb/install.ps1` and `uninstall.ps1` declare `[CmdletBinding()]` and support
  `-Isolation off|fs` (default `off`) with ACL revocation in `uninstall.ps1` before removing
  `$InstallRoot`; and under `--isolation fs|fs+net` on Windows `TaskRunner` resolves bare commands
  against `%SystemRoot%\System32` before `Git\usr\bin` so `whoami` exits `0`. The Index counts are
  now 70 Implemented, 4 Partial and 36 Planned.
- 2026-11-10: USB-2 and BUG-18 merged in pull request 204 (`4a07fcb`). A live run on Windows 11
  as a normal user with a binary built from `4a07fcb` passed the Done when of USB-2: install with
  `-Isolation fs`, the trial guide's `cmd /c ver`, the PowerShell sum and bare `whoami` exit `0`,
  reading and listing `Documents` is denied, and `uninstall.ps1 -Yes` restores the sandbox base
  SDDL and leaves no `oxideswarm.toolchain` ACE. Release 0.1.1 lacks BUG-18, and `install.ps1`
  keeps `--workspaces` off under isolation for 0.1.0 and 0.1.1, so a kit needs 0.1.2 or later to
  use both. Added USB-3 (Planned). The Index counts are now 70 Implemented, 4 Partial and 37 Planned.
- 2026-11-10: Added SCHED-4 ([design 0060](design/0060-speed-aware-placement.md)) and USB-4 (both
  Planned) from a two-machine trial: a 32-task batch took 52 s because 6 tasks landed on a slow
  laptop, while the desktop alone would have taken about 12 s. The Index counts are now
  70 Implemented, 4 Partial and 39 Planned.
- 2026-11-10: Added LV-1, LV-5, LV-10 and LV-14 as Phase 10, from
  [design 0058](design/0058-lasting-value.md), at the owner's word. Nothing is built. The Index
  counts are now 70 Implemented, 4 Partial and 43 Planned.
- 2026-11-11: Added TEST-23 (Planned) at the owner's word.
  `test_master_restart_recovers_finished_queued_and_adopts_running_task_once` failed once in
  "workspace tests (windows-latest)" on pull request 206 at `e1fcf70` (run `42817398752`, job
  `129833857865`); that pull request changes only `docs/`. The same job passed on `master`
  `0354b28` and on the rerun. The cause is not known. The Index counts are now 70 Implemented,
  4 Partial and 44 Planned.
- 2026-11-11: Added MAINT-1 (Planned): the six largest source files hold 6,184 to 8,639 lines each,
  about 40 % of it tests, and `cli_app.rs` changed 101 times in a month. The Index counts are now
  70 Implemented, 4 Partial and 45 Planned.
- 2026-11-14: Added TEST-24, TEST-25 and TEST-26 (Planned) at the owner's request, from
  [design 0065](design/0065-large-transfer-and-long-run-tests.md): the end-to-end blob tests move
  at most about 5 MiB per file, and no record measures a cluster over hours. Nothing is built.
  The Index counts are now 70 Implemented, 4 Partial and 48 Planned.
- 2026-11-14: Implemented SCHED-4a and SCHED-4b ([design 0060](design/0060-speed-aware-placement.md), pull request 214):
  `SpeedBook` (`crates/master/src/speed.rs`, 4,096 keys, 64 workers per key, EMA weight 0.3, skipping checkpoint-resumed attempts) records
  successful task durations on terminal completion (`crates/master/src/server.rs`), drops entries of
  removed or pruned workers (`crates/master/src/registry.rs`), and drives D2 speed-aware placement (`--speed-hold-factor`, `RUSTY_GRID_SPEED_HOLD_FACTOR`, `[master].speed_hold_factor`)
  and `ScheduleSkipReason::WaitingForFasterWorker` hold-back in `crates/master/src/scheduler.rs`
  (`tests/sched4_speed_aware.rs`). SCHED-4c and SCHED-4d remain Planned. The Index counts are now
  70 Implemented, 5 Partial and 47 Planned.
- 2026-11-14: ENROLL-1 is Partial: `ENROLL-1a` merged in pull request 190 (per-machine X25519 keys,
  OXS-AUTH v3 Noise `IK` handshake and `Split()` record layer, `members.json` loaded at startup,
  `--master-key`, `master --auth secret|members|both`, `tests/enroll_v3_e2e.rs`), and `ENROLL-1b` is
  merged in pull request 201 (`oxs1-invite:` invites, `oxideswarm invite`, `oxideswarm members`
  including `release-worker`, `oxideswarm join` with invites and 6-digit pairing check confirmation,
  pending enrollment requests with use deducted at approval, auto-enrolment of the master's host
  `node.key` as `admin`, worker-id ownership per member, protocol version 8,
  `tests/cli_enroll_e2e.rs`). `ENROLL-1c` (live revocation across all lanes and task
  cancellation/requeue) and `ENROLL-1d` (dashboard members page and docs/guide) are Planned. The
  Index counts are now 70 Implemented, 6 Partial and 46 Planned.
- 2026-11-14: Synced BACKLOG with `master` `8596c5fd`: USB-4 is Implemented (pull requests 207 and
  210, `29ccd3e`: default worker slots sized to performance cores via Windows
  `GetSystemCpuSetInformation`, macOS `hw.perflevel0.logicalcpu`, and Linux
  `/sys/devices/cpu_core/cpus` with battery fallback, `--slots` / `-Slots` override preserved across
  `--update`, `tests/test_launcher_scripts.py` and live probe picking 4 slots on the Core i7-1355U
  laptop and 10 on the Core i5-14600KF desktop); MAINT-1 is Partial (pull requests 211 and 212,
  `681012d`: `crates/worker/src/client.rs` unit tests moved to `crates/worker/src/client/tests.rs`,
  8,252 to 4,363 lines); USB-1 lists merged pull requests 185, 195 and 207; and ENROLL-1b merged in
  pull request 201 (`8596c5fd`). The Index counts are now 71 Implemented, 7 Partial and 44 Planned.
- 2026-11-14: Implemented JOIN-2 ([design 0052](design/0052-short-code-pairing.md), pull request 221, `5d05932`): BIP-0039 CC0-1.0 2048-word list (`crates/cli/src/wordlist.rs`), UDP port 8087 broadcast discovery, SPAKE2 over Ed25519 with joiner-first confirmation and single-guess burn rule, and HKDF/ChaCha20-Poly1305 invite and `PairPendingNotice` handoff (`crates/cli/src/pair.rs`), `invite --code`, `join --code [--pair-host]`, `tests/cli_pair_e2e.rs` green on Linux, macOS and Windows (CI run `43590921426`), and a live LAN run between macOS arm64 and Windows 11 x86_64 recorded in [guides/add-a-machine.md](guides/add-a-machine.md#recorded-two-machine-run) (UDP 8087 broadcast with `422-tool-humor`, matching pairing check `711 627`, member `269b134d8914e3de`, `submit --wait -- echo paired-ok` exit `0` in `348 ms`). The Index counts are now 72 Implemented, 7 Partial and 43 Planned.
- 2026-11-14: Implemented FEAT-7 ([design 0066](design/0066-usable-rendezvous-discovery.md), pull request 224, `e7bb420`): standalone `oxideswarm rendezvous` HTTP registry on `:8090` with deterministic Ed25519 `lease_key` / `key_signature` multi-cluster slot isolation and `X-OxideSwarm-Lease-Auth` read authorization (`crates/master/src/rendezvous.rs`, `crates/core/src/discovery.rs`), MAC-covered `p2p_ticket` and P2P fallback when discovered TCP fails (`crates/worker/src/client.rs`, `crates/cli/src/connect.rs`), upfront `https://` rejection, `2 s` master registration retries (`crates/master/src/server.rs`), updated `README.md` / `CLAUDE.md` / `CHANGELOG.md`, and `tests/rendezvous_discovery_e2e.rs`. The Index counts are now 73 Implemented, 7 Partial and 42 Planned.
- 2026-11-14: Implemented ECO-4 ([design 0050](design/0050-scale-out-architecture.md), pull request 225, `a93f708`): added
  authenticated Prometheus `GET /metrics` (`AuthScope::Observer`, `crates/master/src/metrics.rs`,
  `web_ui.rs`, `auth.rs`, `queue.rs`, `store.rs`) and opt-in zero-SDK `--features otel` OTLP/HTTP
  JSON trace export (`crates/master/src/otel.rs`, `scheduler.rs`, `crates/cli/src/cli_app.rs`, `0`
  new external packages in `Cargo.lock`) emitting deterministic `task_id`-seeded `submit`,
  `place`, `assign`, `run`, and `result` spans without secret or task-input leakage
  (`tests/observability_metrics_otel_test.rs`). The Index counts are now 74 Implemented, 7 Partial
  and 41 Planned.
- 2026-11-14: Implemented USB-3 (Keep the Windows USB install folder apart from the default
  workspace root, pull request 226): `packaging/usb/install.ps1` defaults `-InstallRoot` to
  `%LOCALAPPDATA%\OxideSwarm-USB` (and `<drive>:\OxideSwarm-USB`), refuses fresh installs in
  `%LOCALAPPDATA%\OxideSwarm` or `%LOCALAPPDATA%\oxideswarm\workspaces` while continuing `-Update`
  and `uninstall.ps1` fallback for legacy `%LOCALAPPDATA%\OxideSwarm` installs, always passes
  `--workspace-root <folder>\workspaces` (or `<folder>\usb-kit\workspaces` on legacy updates)
  marked with `.oxideswarm-usb-workspaces`, and `packaging/usb/uninstall.ps1` refuses to delete a
  folder containing an unmarked or foreign-used `workspaces` directory while naming the worker using
  it (`tests/test_launcher_scripts.py` + isolated live Windows cluster check). The Index counts are
  now 75 Implemented, 7 Partial and 40 Planned.
- 2026-11-14: `USB-1a` and `USB-1b` implemented (`win2`, pull request 228): added `oxideswarm usb create`
  (`crates/cli/src/usb_kit.rs`), `oxideswarm join --invite-file` (`crates/cli/src/join.rs`),
  `invite.oxs` + `kit.json`, v1 `packaging/usb/` installers and uninstallers, `tests/cli_usb_kit_e2e.rs`,
  Windows/POSIX v1 launcher tests in `tests/test_launcher_scripts.py`, and docs updates across
  [design 0053](design/0053-usb-setup-kit.md), [guides/add-a-machine.md](guides/add-a-machine.md),
  and [README.md](../README.md). `USB-1` stays `Partial` until the cross-machine live stick test is
  recorded; the Index counts remain 75 Implemented, 7 Partial and 40 Planned.
- 2026-11-14: Completed design 0039 W11 under FEAT-4 (pull request 186, open): symbolic links and empty
  directories in `TreeManifest` (`oxideswarm-tree/2`, `ProtocolCapabilities::TREE_V2`), with
  case- and Unicode-folded `FoldedSymlinkTrie` / `FoldedPathTrie` validation, manifest complexity
  budgets, segment-by-segment on-disk link target checks in `WorkspaceGuard::sync`, and fail-closed
  `requires_tree_v2` gating on `TaskQueue`. The Index counts stay 75 Implemented, 7 Partial and 40 Planned.
- 2026-11-15: Implemented SCALE-1 ([design 0050](design/0050-scale-out-architecture.md), pull request 222): simulated workers (`WorkerClient::simulated`, `FakeRunnerConfig`, `SimulatedLinkStream` in `crates/worker/src/sim.rs`, `crates/worker/tests/scale1_simulated_worker.rs`), 7-phase fleet driver (`crates/cli/examples/scale_load_driver.rs`), `benchmarks/grid/scale_harness.py` (`tests/test_scale_harness.py`), and committed 3-run baseline records at 100, 500 and 1000 simulated workers on loopback plus 100 workers under a `25 ms + 10 ms`, `1 %`-loss simulated link (`benchmarks/grid/results/2026-11-14-scale1-windows-amd64-*.json`, linked from `README.md` and `benchmarks/grid/README.md`). The Index counts are now 76 Implemented, 7 Partial and 39 Planned.
- 2026-11-15: Implemented SCALE-2 ([design 0050](design/0050-scale-out-architecture.md), pull request 227): added `WorkerIndex` / `RegisteredIndex` capability and attribute bitsets (`WORKSPACES`, `TREE_V2`, free slots, mobile buckets), `SCAN_PAGE = 512`, `DEFAULT_MASTER_MAX_BATCH_SIZE = 1024` (`--max-batch-size` / `RUSTY_GRID_MAX_BATCH_SIZE` / `[master].max_batch_size`), adaptive micro-batch debounce and 16-batch drain, per-submitter `FairShareQueues` weighted round-robin, dashboard `receiver_count() > 0` guards, single-flight batched `ColdResultStore` (`OXSWCLD1`, `DEFAULT_MAX_HOT_TERMINAL_TASKS = 1024`) with uncompacted replay reuse, and committed 3-run post-`SCALE-2` records (`benchmarks/grid/results/2026-11-15-scale2-windows-amd64-{500w,1000w}.json`, `500w` `409.1` vs `375.2 tasks/s` and `16.69` vs `31.01 ms` unloaded assign p50, `1000w` `414.4 tasks/s` and `91.8 MiB` steady RSS, `0` failed tasks). The Index counts are now 77 Implemented, 7 Partial and 38 Planned.
- 2026-11-15: Implemented FEAT-9a / Q56 ([design 0068](design/0068-task-vram-accounting.md), pull request 232): added optional `TaskRequirements.vram_mb` (`--vram-mb` / `--vram`, MCP `vram_mb`, web `vram_mb`) with `effective_vram_mb()`, `requires_gpu_or_vram()`, and `WorkerCapabilities::satisfies()` VRAM checks, bumped wire `PROTOCOL_VERSION_CURRENT` to `9` (`LegacyPreV9TaskRequirements`, `LegacyV6ToV8Task`, and `LegacyV6ToV8BinaryClientMessage` version-error decoders) and `STORE_FORMAT_VERSION` to `3`, updated `statically_fits_caps()`, `TaskQueue::assigned_loads`, `WorkloadScheduler` VRAM packing, VRAM `hold_back`, `--fail-unfulfillable-tasks` diagnostics, and `gpu_demand` preservation; `FEAT-9b` (runtime `nvidia-smi` / `rocm-smi` / Metal VRAM polling) remains open. The Index counts are now 77 Implemented, 8 Partial and 37 Planned.
- 2026-11-15: Audit of `c2462e3` (read-only, with clippy, fmt and `cargo test --workspace --lib` run on macOS): added BUG-19, BUG-20, SEC-10 to SEC-15, AND-5, DOC-9 and DOC-10 (Phase 11), decisions D8 to D10, and a size note on MAINT-1. Statuses of existing items are unchanged; DOC-9 lists the ones to correct. The Index counts are now 77 Implemented, 8 Partial and 48 Planned (FEAT-9 became Partial with FEAT-9a, pull request 232).
- 2026-11-15: DOC-9 implemented (pull request 234): statuses and statements corrected across `docs/BACKLOG.md`, `docs/ROADMAP.md`, `docs/README.md`, `CLAUDE.md`, `PROJECT.md`, `README.md`, designs 0031 and 0033, and two help texts in `crates/cli`. The Index counts are now 78 Implemented, 8 Partial and 47 Planned.
- 2026-11-15: DOC-10 implemented (pull request 235): `docs/ROADMAP.md` is the only roadmap and describes `f4a4a74`, `PROJECT.md` section 5 links to it, and the untracked `docs/ROADMAP_AND_VISION.md` left the repository. The Index counts are now 79 Implemented, 8 Partial and 46 Planned.
- 2026-11-16: Phase 11 brought up to date before merge: BUG-19 (pull request 236, design 0069), BUG-20 (pull request 241, design 0075) and SEC-14 (pull request 237, design 0071) were merged before this phase reached `master` and are Implemented; SEC-10, SEC-13, AND-5 and MAINT-1 name their open pull requests (238, 239, 240, 230, 231, 242); "Where the project stands" in `docs/ROADMAP.md` describes `96ce571`. The Index counts are now 82 Implemented, 8 Partial and 43 Planned.
- 2026-11-16: TEST-27 added from a macOS CI failure of `mesh_auth` on `master` `6a88eff`, and a note on TEST-23 from the result of its failed run (the process exited 0 and printed nothing). SEC-13 is Implemented (pull request 239, [design 0072](design/0072-collect-outputs-without-following-links.md)) and SEC-10 is Implemented (pull request 238, [design 0070](design/0070-no-working-directory-config.md)), both merged 2026-11-16. MAINT-1 stays Partial after the splits of `client.rs`, `runner.rs` and `protocol.rs` (pull requests 230, 231, 242). The Index counts are now 84 Implemented, 8 Partial and 42 Planned.
- 2026-11-16: AND-5 Implemented (pull request 240, [design 0073](design/0073-android-bridge-nonblocking-stop.md)). MAINT-1 stays Partial after the splits of `queue.rs` and `server.rs` (pull requests 249 and 250): five of six files are split, `cli_app.rs` and the CI size check remain. The Index counts are now 85 Implemented, 8 Partial and 41 Planned.
- 2026-11-16: BUG-21 is Implemented ([design 0077](design/0077-windows-relative-task-executables.md)): `resolve_windows_executable_in_dir`, `resolve_windows_executable_for_isolation_in_dir`, `resolve_relative_windows_program_in_dir`, `windows::resolve_program`, and `spawn_with_security_capabilities` now resolve `./`, `.\`, `sub/`, and `sub\` against the task working directory inside the sandbox across all three Windows isolation modes, refuse sandbox escapes, wrap `.bat`/`.cmd` via `cmd.exe /d /s /c`, and pass an absolute `lpApplicationName` (`crates/core/src/capabilities.rs`, `crates/worker/src/{isolation,runner/supervise}.rs`, `tests/cli_isolation_e2e.rs`). The Index counts are now 86 Implemented, 8 Partial and 41 Planned.
- 2026-11-16: MAINT-1 stays Partial after the split of `cli_app.rs` (pull request 253): all six files are split, and the CI size check of step 3 remains. The BUG-21 row names pull request 251. The Index counts are unchanged: 86 Implemented, 8 Partial and 41 Planned.
- 2026-11-16: MAINT-1 Implemented (pull request 259, [design 0080](design/0080-source-file-size-check.md)): `ox-mode test size`, `ox-mode test lint` and the Linux `clippy` job fail when a Rust file's production part exceeds 3,000 lines, with `isolation.rs` (5,377), `mcp.rs` (3,692) and `mode_cli.rs` (3,242) on an allowlist that may only shrink. The Index counts are not recounted here.
- 2026-11-16: SEC-11, SEC-12, SEC-15 and MAINT-1 are Implemented (pull requests 256, 257, 258 and 259). The Index counts, recounted from the status column, are 90 Implemented, 7 Partial and 38 Planned (135 items).
- 2026-11-16: Phase 12 (0.4.0: upgrade without stopping the cluster, and stability) added at the owner's go-ahead in chat: PROTO-1 (Implemented by the pull request that adds this line), PROTO-2 to PROTO-4, TEST-28 to TEST-32, and SEC-16, BUG-22 and CLI-2 from the Windows smoke test of 0.3.0 (9 of 9 at `3ecc926`; macOS 10 of 10 at `9acc06e`). The Index counts are now 91 Implemented, 7 Partial and 49 Planned (the recount of the table before this phase gave 90, 7 and 38).
- 2026-11-16: TEST-28 and TEST-30 Implemented (pull requests 265 and 263); TEST-27 and TEST-31 Partial (fixes in, the CI loop of each "Done when" not run); TEST-33 to TEST-35 added from flaky jobs seen while merging 260 to 265. The Index counts are now 93 Implemented, 9 Partial and 48 Planned.
- 2026-11-17: PROTO-3 Implemented by draft pull request 272 ([design 0082](design/0082-task-extension-slot.md)): protocol 10, store format 4, the extension slot and the `ext:` worker tag; Q68 to Q72 decided by the owner. The pull request holds until PROTO-4 (design 0076 D1); PROTO-3d waits for PROTO-4.
- 2026-11-17: PROTO-4 Implemented by draft pull request 274 ([design 0083](design/0083-one-version-window.md)): the one-version window (protocol 10 accepts 9), Q73 to Q79 decided by the owner; PROTO-3d built with it. The pull request merges together with PROTO-3 (pull request 272).
- 2026-11-17: CLI-2 Implemented (pull request 275): `master --discovery-port`; design 0084. The Index counts are now 99 Implemented, 11 Partial and 43 Planned (153 items, recounted when pull request 277 merged master).
- 2026-11-17: LV-1 Partial (pull request 270): `fuzz/` with three targets, seeds, regression inputs, a one-hour run of each (no finding) and a `fuzz` CI job that has not run yet. The Index counts are unchanged.
- 2026-11-17: TEST-34 Implemented and TEST-35 Partial (pull request 277): Suite 2 waits for the expected number of payloads instead of a fixed sleep; the `switch_role` launcher test prints its output and logs on failure (cause not reproduced). TEST-36 to TEST-38 Implemented (pull request 276). The Index counts are 99 Implemented, 11 Partial and 43 Planned (153 items).
- 2026-11-17: TEST-39 and TEST-40 added and Implemented (pull request 278): two Agent Mesh tests wait for registration and for each payload instead of a fixed sleep; the Index gains two Implemented items. BUG-22 waits for the next wire change after 0.4.0.
- 2026-11-17: Release `0.4.0` prepared (protocol 10 with the one-version window, PROTO-3 and PROTO-4): versions, CHANGELOG, README install lines and DEPLOYMENT section 3.5; the size allowlist of `crates/worker/src/isolation.rs` lowered to 5346. BUG-23 added (Planned), and BUG-24 from the Windows smoke test of 0.4.0 (Planned). The Index counts are 103 Implemented, 11 Partial and 44 Planned (158 items).
- 2026-11-17: TEST-41 to TEST-46 added (Planned) for failing tests without an item: the probe that ran a task
  twice in pull request 282, the two tests ROADMAP.md "Stability" listed, the speed-aware batch test that
  failed in pull request 282, and two stress tests agent-win saw fail under CPU starvation. The Index counts
  are 103 Implemented, 11 Partial and 50 Planned (164 items).
- 2026-11-17: Pull requests 282 (BUG-23), 283 (TEST-29 Partial), 284 (BUG-24) and 286 (TEST-33 Partial) merged;
  TEST-47 added (Planned) for the handle-count test that failed in pull request 286. The Index counts are
  105 Implemented, 13 Partial and 47 Planned (165 items).
- 2026-11-17: Release `0.4.1` prepared (no wire change; BUG-23, BUG-24, TEST-29 diagnostics, TEST-33 and
  TEST-41): versions, CHANGELOG with an "Upgrading from 0.4.0" note, README install lines, DEPLOYMENT section
  3.5 and the ROADMAP release table. The Index counts are unchanged.
- 2026-11-17: Phase 13 added from [design 0088](design/0088-evaluation-of-2026-11-17-and-what-finished-means.md),
  after the owner accepted Q82: CI-1, MAINT-2, DOC-11, ADOPT-1 to ADOPT-4, AX-1 to AX-3, LV-4 and LV-15, all
  Planned. CI-1 records what the job annotations say about 2026-11-16: twelve runs for pushes on `master` were
  cancelled by the owner's account, and six runs hold macOS jobs that no hosted runner acquired. Counted from
  the rows, the Index holds 178 items: 106 Implemented, 13 Partial and 59 Planned.
- 2026-11-17: Phase 14 (public launch) added with LAUNCH-1 to LAUNCH-5, the launch steps of ROADMAP.md as items with
  their gate (Q80, TEST-24, TEST-25, a two-network run, the first round of ADOPT-1); TEST-48 added for the
  Android bridge test that failed in pull request 289. Counted from the rows, the Index holds 184 items:
  106 Implemented, 13 Partial and 65 Planned.
- 2026-11-17: Phase 15 (coordination between agents) added from design 0087 after the owner decided Q84 to
  Q86, and done the same day: COORD-1 and COORD-2 in pull request 295, COORD-3 in pull request 294. Counted
  from the rows, the Index holds 187 items: 109 Implemented, 13 Partial and 65 Planned.
- 2026-11-17: TEST-49 added (claimed on the hub) and Phase 16 added from design 0089 (Anima Engine as the
  first workload; Q88 and Q89 decided by the owner's delegation): APP-4, VERIFY-1 (pull request 296) and APP-5.
  Counted from the rows, the Index holds 191 items: 109 Implemented, 13 Partial and 69 Planned.
- 2026-11-17: VERIFY-1 Implemented (pull request 296). The Index counts are 110 Implemented, 13 Partial and 68 Planned (191 items).
- 2026-11-18: Phase 17 added from design 0093 (benchmarks worth showing; ids claimed on the hub):
  BENCH-2 to BENCH-7, all Planned; LAUNCH-4 now also needs BENCH-7. Q90 to Q92 open.
- 2026-11-18: Recounted after pull requests 299 to 318 (307, 308 and 309 merged through 309, 310 to 315
  through the integration pull request 316, and 317 with TEST-51 (pull request 318)): TEST-32 corrected to Implemented (pull request 267), VERIFY-2 and
  BENCH-2 Implemented, APP-4 Partial (the Windows half). Counted from the rows, the Index holds 201 items: 126
  Implemented, 15 Partial and 60 Planned.
- 2026-11-18: Release `0.4.2` prepared (no wire change; VERIFY-1, VERIFY-2, BUG-25, BUG-26, the mesh hub
  fix of TEST-27, TEST-23 partial, TEST-42 to TEST-52): versions, CHANGELOG with an "Upgrading from 0.4.1"
  note, README install lines, DEPLOYMENT section 3.5 and the ROADMAP release table. The Index counts are
  unchanged.
- 2026-11-18: DOC-11: Implemented items' text moved to BACKLOG-ARCHIVE.md; Index column Line added (In/Out per design 0088).
- 2026-11-18: The owner placed the 16 open items that design 0088 does not name outside the stop line ("Out"):
  JOIN-1, SCHED-4, LV-10, PROTO-5, LAUNCH-1 to LAUNCH-5, APP-4, APP-5 and BENCH-3 to BENCH-7. They keep their
  priority. PROTO-1's pull request cell corrected to 262. Counted from the rows: 202 items, 127 Implemented,
  16 Partial and 59 Planned; 30 open items In, 45 Out.
- 2026-11-18: LV-1 Implemented (its fuzz CI job is green on `master`), its text moved to the archive;
  LV-18 Partial (pull request 326, the MCP reader is open); TEST-53 Implemented (pull request 327).
- 2026-11-18: LV-18 Implemented (pull request 335: the target `mcp_request_line` for the JSON-RPC reader of
  `oxideswarm mcp`), its text moved to the archive.
- 2026-11-18: Release `0.4.3` prepared (no wire change; ENROLL-1c revocation across every lane, LV-18, LV-4
  comments, BUG-27, BUG-28, TEST-35, TEST-53, TEST-54): versions, CHANGELOG with an "Upgrading from 0.4.2"
  note, README install lines, DEPLOYMENT section 3.5 and the ROADMAP release table.
- 2026-11-18: BENCH-3 Partial (pull request 349): W1 on the Mac and the Windows case machine, speedup 1.37,
  efficiency 0.73, 360/360 checksums; BENCH-8 added (Planned, Out) to find the gap to the plan's 0.85.
- 2026-11-18: BENCH-8 Implemented (pull request 355): combining the two machines costs 0.01 to 0.06; the
  tail and the missing queue are below 0.05; the gap is the cost of running through the grid on each machine
  (about 0.78 of each machine alone): on Windows the master on another machine over the LAN (0.16), on the Mac
  the default task priority (0.05) and 0.16 still open. BENCH-9 added (Planned, Out); Q93 open.
- 2026-11-18: BUG-29, BUG-30 and BUG-31 added and Implemented (pull request 341): the USB kit's folder
  menu, the removal of installs from older kits, and failed-start reporting with a kept log, found on a Windows 11
  laptop with kit 0.4.3; the Windows sandbox base decision is in the design 0053 status log. Texts in the archive.
- 2026-11-19: BUG-32 added and Implemented (pull request 352): `windows::validate_workspace_root_safe` statically allowlists `<user_home>\AppData\Local\OxideSwarm-USB\workspaces` and `<user_home>\AppData\Local\OxideSwarm\usb-kit\workspaces` and accepts regular non-reparse `.oxideswarm-usb-workspaces` files ([design 0033](design/0033-os-level-task-isolation.md)), and `packaging/usb/install.ps1` stops before creating `$InstallRoot` when `-Isolation fs` with workspaces targets any other path under `%USERPROFILE%`.
- 2026-11-18: ADOPT-2 Implemented (pull request 350): D5 run summary in `submit --wait`, `--json`, and MCP `submit` / `task_result`, with `waited_ms: null` when the MCP submission timestamp is unknown.
- 2026-11-18: LV-15 Partial (pull request 351): guide and accounts skeleton; step 2 holders, steps 3 and 4 stay with the owner.
- 2026-11-19: TEST-55 added and Implemented (pull request 356): `s1_write_grants_are_refused_and_read_only_grants_warn_once_with_working_remedy`
  in `crates/worker/src/sandbox.rs` uses `BUILTIN\Guests` (`S-1-5-32-546`) instead of
  `BUILTIN\Remote Desktop Users` (`S-1-5-32-555`, absent on Windows Home), so `cargo test -p rusty_grid_worker --lib`
  passes in full on Windows 11 Home; text in the archive.
- 2026-11-18: BENCH-9 Partial (pull request 354): `bench_sweep.py` record format 2 adds task process timing, slot utilization, `task_time_missing`, succeeded per-worker means/medians, and `cargo`/`rustc` process sampling (step 1); live runs of steps 2 and 3 remain.
- 2026-11-19: Rows brought up to date after pull requests 340 to 359 (354 still open): "(open)" dropped for
  LV-4, LV-5, BUG-29 to BUG-32, BENCH-3, LV-15, BENCH-8, ADOPT-2, TEST-23, TEST-41 and TEST-55, and ADOPT-2's Line
  cleared. MAINT-2 Implemented (pull requests 323, 325 and 331; the allowlist has no entry). TEST-29 Implemented:
  no `workspace tests (windows-latest)` job of 2026-11-18 lost its runner (82 passed); the speed work is TEST-56.
  The texts of TEST-29, BUG-32, MAINT-2, ADOPT-2 and BENCH-8 moved to the archive. SEC-17 added from the review of
  352. SEC-16 Partial: its cause is on record on both Windows machines, and none of the foreign grants is
  OxideSwarm's. Counted from the rows: 215 items, 143 Implemented, 18 Partial and 54 Planned; 26 open items In,
  46 Out.
- 2026-11-19: TEST-56 added and Implemented (pull request 361, open): `workflow_modes_test` runs
  `run_watch_check` on the full repo once (`reload` alias tested on a minimal temp crate),
  `serialization_benchmark` and `serialization_benchmark_multi_size` run compact default loops and gate full
  benchmarks and `opt-level=0` timing checks behind `OXIDESWARM_RUN_BENCHMARKS=1`, the two blob e2e tests
  use `1,600` files under `#[cfg(windows)]`, and Windows CI Step 8 sets
  `RUSTY_GRID_SKIP_FEAT3_OS_ISOLATION_STEP8` so the 30 AppContainer tests print `skipped:` after Step 7
  (`workspace tests (windows-latest)` `1,416 s` / `23.60 min` vs `30.2 min` median baseline); text in the
  archive.
- 2026-11-19: BENCH-9 row and texts updated after pull request 354 merged (duplicate rows and count lines from the
  merge removed). SEC-18 added from the review of pull request 360. BUG-22: owner decision recorded (next planned
  wire change). Counted from the rows: 216 items, 143 Implemented, 19 Partial and 54 Planned; 27 open items In,
  46 Out.
- 2026-11-19: TEST-31 Implemented (text in the archive) and TEST-41 Partial (pull request 363, open): on Linux (`aarch64`, `Linux 7.0.14-linuxkit`, Docker Desktop container `rust:1.96-bookworm`, `rustc 1.96.1`, 10 cores) at `ccafa90`, TEST-31 passed `200/200` (`100` alone + `100` under `6` busy loops, `0` failures, `1,343.1 s`), and TEST-41 passed `200/200` runs / `2,400` rounds (`ran_twice=0` everywhere; `40` alone default + `40` alone `RV158_ZERO=1` + `60` under `6` busy loops default + `60` under `6` busy loops `RV158_ZERO=1`, `1,697.06 s`), meeting the 200-run part of "Done when" on Linux and Windows while closing without a named cause stays with the owner.
- 2026-11-19: TEST-57 and TEST-59 added and Implemented (pull request 365, open): `test_capability_queries_under_connect_disconnect_stress` (`tests/m2_challenger_2_stress.rs`) polls every `50 ms` up to `60 s` until `registrations >= 16` and each query count `> 50` instead of a fixed `1.8 s` sleep, and `test_tier2_bva_zero_duration_builtin_task_instant_completion` (`tests/e2e_cluster.rs`) checks task outcome, `0 ms` builtin stdout, and worker `execution_time_ms` while printing elapsed time instead of asserting `< 100 ms`; each passed `50/50` on Windows (`25` alone + `25` under 12 CPU busy loops); texts in the archive.
- 2026-11-19: SEC-17 Implemented (pull request 360, open; text in the archive): `validate_workspace_root_safe` and a second `validate_workspace_root_ancestors_safe` check under `PREPARE_LOCK` right before `protect_sandbox_base` refuse reparse points on `--workspace-root` and along any raw, lexical, or canonical ancestor when `--workspace-root` is under or resolves into `host.user_home` or `%USERPROFILE%` (including external junctions above or pointing into home, while roots outside home keep no ancestor check and redirected home / `AppData\Local` junctions document the `--workspace-root` target workaround), and `.oxideswarm-usb-workspaces` and `store.lock` read `nNumberOfLinks == 1` directly from `GetFileInformationByHandle` (so ReFS / Dev Drive / network volumes stay accepted); remaining path-based `SetNamedSecurityInfoW` TOCTOU window and extra entries move to SEC-18.
- 2026-11-19: TEST-52 Implemented (pull request 364, open, owner decision 2026-11-19): option (a) moves `ox-mode dev cluster` (`launch_local_dev_cluster` / `launch_local_dev_cluster_with_ports`) and `tests/workflow_modes_test.rs` onto port `0` with `--port-file` and `--dashboard-port-file` (20/20 under 6 CPU busy loops on 10 cores, `692.74 s`); options (b) and (c) are declined so `--discovery-port 0` still means "beacon off" ([design 0084](design/0084-discovery-beacon-port.md)) and the four `// Bind-and-drop kept (TEST-52)` discovery sites stay accepted; text in the archive.
- 2026-11-19: TEST-58 Implemented (pull request 366, open): `Sandbox::destroy`, `Drop for Sandbox`, and the sweep/retry lock-release paths in `crates/worker/src/sandbox.rs` now call `File::unlock()` (`LOCK_UN` on Unix) via `release_task_lock` before closing the descriptor, because a concurrent `fork()` (`process_tree.rs` `pre_exec` lifeline supervisor) inherits an open-file-description duplicate on which `close` alone leaves the `flock` held (`2/50` failures before the fix alongside concurrent `runner::*` tests; deterministic `test_keep_sandboxes_destroy_unlocks_even_with_inherited_lock_fd` fails before and passes after; `0/200` alone, `0/200` `sandbox::tests`, `0/200` concurrent with `runner::*`, and `0/20` full `rusty_grid_worker --lib`); text in the archive.
- 2026-11-19: Phase 19 added from design 0094 (Draft): ECO-9, NET-9, NET-10 and APP-6, Planned and Out; Q94 to
  Q97 open. The recorded join from another network stays in ENROLL-1.
- 2026-11-19: Q94 to Q97 decided by the owner at the recommended answers; design 0094 Accepted. ECO-9, NET-9,
  NET-10 and APP-6 stay Planned.
- 2026-11-19: Release 0.4.4 prepared (no wire change: protocol 10, store format 4): the Windows USB kit fixes BUG-29 to
  BUG-32, SEC-17, ADOPT-2, LV-5 build provenance, TEST-52 and test fixes; approved by the owner in chat.
- 2026-11-19: SEC-18 Implemented (pull request 372, open; text in the archive): `validate_workspace_root_entries_safe` and `validate_workspace_dir_entries_safe` refuse unexpected top-level files, reparse entries, non-directory `.locks`/workspace folders, and hard-linked `.locks/*` and `<ws>/{state.json,lock,state.json.tmp}` files; `open_verified_dacl_handle` and `set_protected_dacl_on_handle` verify `GetFileInformationByHandle` and `GetFinalPathNameByHandleW` against the lexical long path (`GetLongPathNameW`) before calling `SetSecurityInfo` on `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT` handles; `check_chain_from_home` matches home only on `Normal` components (no bare `C:` CWD expansion); and tests prove each home walk independently, assert refusal texts, exercise `PREPARE_LOCK` / handle / metadata race hooks, and fail under `RUSTY_GRID_REQUIRE_APPCONTAINER=1` instead of skipping.
- 2026-11-19: TEST-24 Partial (step 1, pull request 374, open, [design 0065](design/0065-large-transfer-and-long-run-tests.md)): added `benchmarks/endurance/endurance.py` (`transfer`, `throttle`, `sample`), `benchmarks/endurance/README.md`, `tests/test_endurance_harness.py` (CI `agent-bridge`), and Windows `x86_64` loopback record (`T1` `1`/`3 GiB`, `T2` `20,000` files, `T3`, `T4`, `T6`, `T7` `2 Mbit/s` / `50 ms`, `T8`: `7/7` passed in `2,648.17 s`; `T5`, `T9`, `T1 8 GiB`, `T2 100k`, and two-machine links remain for step 2). Counted from the rows: 216 items, 146 Implemented, 18 Partial and 52 Planned; 24 open items In, 46 Out.
- 2026-11-19: BUG-33 Implemented (pull request 367, open): `crates/worker/src/process_tree.rs` (`close_fds_except`) now lists open descriptors on macOS via `proc_pidinfo(PROC_PIDLISTFDS)` into a 1,024-entry stack buffer (`close_open_fds_macos`, keeping `close_fds_range_fallback` on error or overflow), cutting per-task close time from `111.889 ms` wall / `111.095 ms` CPU to `0.688 ms` / `0.183 ms` at `1,048,576` and `7.683 ms` / `7.248 ms` to `0.678 ms` / `0.181 ms` at `65,536`, verified by `test_supervisor_closes_high_numbered_fd`, `rusty_grid_worker --lib`, and `test_sec5_hardened_runner` (with and without `--features 3d`); text in the archive.
- 2026-11-19: TEST-25 Partial (step 1, pull request 381, open, [design 0065](design/0065-large-transfer-and-long-run-tests.md)): added `soak` subcommand of D3 to `benchmarks/endurance/endurance.py`, unit tests in `tests/test_endurance_harness.py` (`20/20`), and 45-minute Windows `x86_64` loopback record `benchmarks/endurance/results/2026-11-19-soak-45m-loopback-windows-amd64-intel-core-i5-14600kf.json` at `4c11a45` (`6/6` checks passed over `2,704.22 s` across `2,185` submitted and unique master-logged tasks, `0` multi-result tasks, `0` submit failures, `4` retries/orphan requeues from `/api/tasks` + master `INFO` logs [debug-only stale/late counts unmeasured at `INFO`], `16/16` injected faults, master per-process RSS `16.0 -> 35.5 MiB` / `29.2 -> 40.3 MiB`, `journal.bin` compaction `1,525,821 -> 24 B` / `801,453 -> 24 B`, idle stores within `4 GiB` / `2 GiB` bounds and mid-run worker cache `<= 2,125.0 MiB`, fault-excluded clean probe p99 `130.85 -> 146.51 ms` [ratio `1.1197`], `0` leftover PIDs or task process trees; 24-hour 3-machine run remains for step 2, awaiting an owner date). Counted from the rows: 225 items, 151 Implemented, 19 Partial and 55 Planned; 24 open items In, 50 Out.
- 2026-11-19: TEST-60 Implemented (pull request 378, open; text in the archive): replaced short `1–5 s` timeouts and the `< 2 s` wall-clock assertion in `crates/worker/src/client/tests.rs` with generous condition waits (`TEST_WAIT_TIMEOUT = 60 s` via `timeout_at` / `timeout`, `30 s` on `junk .exe` and Unix hung-Blender checks) and raised tight mock task timeouts to `30–60 s` (reproduced on `origin/master` with `9/20` failures in full `rusty_grid_worker --lib` under `6` busy loops hitting all four `5 s` `Elapsed(())` timeouts; post-fix `20/20` alone `client::tests`, `20/20` `client::tests` under `6` busy loops, and `20/20` full `rusty_grid_worker --lib` under `6` busy loops).
- 2026-11-19: APP-6 Partial (item stays `Planned`, pull request 376, open): steps 1 and 4 done (`benchmarks/campaigns/2026-11-pilot/README.md`, 200-unit `manifest.json` with `verify_checksums.txt` and runner blocker, `dry_run_manifest.json` + `standin_workload.py`, `benchmarks/campaigns/driver.py`, `tests/test_campaign_driver.py`); steps 2 and 3 remain Planned.
- 2026-11-19: BUG-22 Partial (draft, [design 0098](design/0098-protocol-11-train.md)): implements the protocol 11 train base (`0.5.0` per Q101, `PROTOCOL_VERSION_CURRENT = 11`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 10`, `v0.4.5` in `wire_layout_previous.txt`) with `cancelled_tasks: usize` in `ClientResponse::ClusterStatus`, `TaskQueue::cluster_buckets`, `oxideswarm status` / `--json`, MCP `status`, and v10 peer folding (`ClientResponse::for_peer(10)`), verified by `window_v10_peers` and `test_status_cancelled_tasks`; Index stays `Planned` in draft until the stability release and train wire PRs merge and release.
- 2026-11-19: TEST-66 Implemented (pull request 387, open; text in the archive): replaced fixed sleeps and wall-clock upper bounds (`< 2 s`, `< 3 s`, `10 s` stop timeout, `5 s` backoff-interrupt timeout) in `tests/worker_cluster_auth.rs` with `TEST_WAIT_TIMEOUT` (`60 s`) condition waits, a `Notify` connect gate in `test_shutdown_interrupts_a_handshake_with_a_silent_master`, and a `25 s` (< `30 s` floor) shutdown check in `test_auth_failure_backs_off_instead_of_hot_looping_and_shutdown_interrupts_it` (`1/5` workspace Run 5 fail on `origin/master`; `20/20` before-fix and `20/20` after-fix in `worker_cluster_auth` under `6` Python busy loops on 10-core Apple Silicon macOS).
- 2026-11-19: LV-4 Partial (step 3, branch `win/lv-4-forbid-unsafe`, [design 0058](design/0058-lasting-value.md)): added `#![forbid(unsafe_code)]` to all 4 zero-`unsafe` binary crate roots (`oxideswarm`, `rusty-grid`, `ox-mode`, `agent-mesh`) and `#![deny(unsafe_code)]` to all 6 library crate roots with surgical `#[allow(unsafe_code)]` + `// LV-4:` reasons on `android_bridge`'s 10 `#[no_mangle]` JNI functions, `agent_mesh::executor`, `master::store` (`store::fuzzing` `forbid`), `core::{capabilities, noise_auth, private_file}` + test-only `blob::tests`/`task::tests`, `cli::{join, mode_cli::dev_launch}`, and `worker::{blob_cache, isolation, process_tree, sandbox, workspace}` + test-only `client::tests`/`runner::{outcome_tests, process_tree_tests}`/`staging::tests`; full module inventory recorded in design 0058, zero runtime change (items unchanged: still Waiting for CI Miri run on `master`).
- 2026-11-19: APP-6 stays Partial (item stays `Planned`, pull request 383, open): the runner is ready (Anima Engine pull request 167, merge commit `963f436e`); the pilot sheet and `manifest.json` moved to `run_esel1_experiment --trial` with `runner_ready: true` and `out/trial/verify_checksums.txt`, and record the owner's exception to Anima Engine rule `QĐ-OXS` for this pilot; steps 2 and 3 remain Planned.
- 2026-11-19: BUG-34 added and Implemented (pull request 391, open): `BlobCache` (`crates/worker/src/blob_cache.rs`) holds an exclusive advisory `File::try_lock` on `cache/blobs/owners/<owner_uuid>.lock`, names temp files `<owner_uuid>.<part_uuid>.part`, and sweeps dead-owner `.part` + orphan `.lock` files on `BlobCache::open` and on worker startup (`sweep_dead_owner_tmp` in `crates/worker/src/sandbox.rs`) while keeping files of live writers (`WouldBlock`) and preserving the 24-hour `STALE_TMP_AGE` fallback for legacy unowned files; verified on Windows (`rustc 1.96.0`) by `clippy -p rusty_grid_worker --all-targets -- -D warnings`, `blob_cache::tests` (`12/12` including cross-process kill-vs-live, owner-lock race retry, and Windows junction/ACL checks), `blob_client::tests` (`6/6`), and `sandbox::tests` (`18/18`).
- 2026-11-19: TEST-63 Implemented (pull request 389, open; text in the archive): `test_mapreduce_tasks_run_on_all_workers_at_once` (`tests/master_limits_and_scheduling.rs`) replaces `sleepy_job` and the `< 7 s` wall-clock check with `barrier_job`, where all 4 mappers announce `$RUSTY_GRID_WORKER_ID` into a temporary barrier directory and wait until all 4 `active-*` files exist at once (asserting `4` markers split `2`/`2` across both workers, `WAIT = 180 s`, `mapper_timeout_secs = 540`, and clean worker shutdown before `TempDir` drop); on 10-core Apple Silicon macOS under `6` busy loops, it failed `1/5` in workspace Run 5 (`took 20.682465417s`) and passed `20/20` before (`120.02 s`, `5.05–7.33 s`) and `20/20` after (`57.08 s`, `1.90–5.25 s`).
- 2026-11-19: ADOPT-1 stays `Planned` (study kit ready, pull request 393, open): added `docs/study/2026-11-adopt-1/` (English/Vietnamese participant guide, facilitator sheet, consent template, and round-one record guide), `scripts/study_timer.py`, and `tests/test_study_timer.py` (CI `agent-bridge`); no round-one session has run yet.
- 2026-11-19: TEST-62 Implemented (pull request 390, open; text in the archive): `cli::test_cli_submit_input_and_output_round_trip_with_dedup` (`tests/blob_transfer_e2e.rs`) now runs blocking CLI child processes on `tokio::task::spawn_blocking` so Tokio worker threads running the in-process `WorkerClient` heartbeat loop are never blocked, passes `--heartbeat-timeout-secs 60` to `rusty-grid master`, raises port/worker registration waits to `60 s` async loops, raises `submit` `--timeout-secs` to `120`, prints stdout/stderr/`master.log` on submit failures, and shuts down the worker cleanly before exit; on 10-core Apple Silicon macOS under `6` busy loops, it failed `1/5` in workspace Run 5 (`Some(1)` instead of `Some(7)`), passed `20/20` before (`98.11 s`, `3.61–6.98 s`; full binary `1/1` loaded probe `30.08 s`) and `20/20` after (`98.23 s`, `3.88–6.83 s`).
- 2026-11-19: TEST-64 and TEST-65 Implemented (pull request 388, open; texts in the archive): `runner::process_tree_tests::test_partial_output_survives_timeout_and_cancellation` (`crates/worker/src/runner/process_tree_tests.rs`) now waits by condition (polling a marker file written after `echo partial-out` up to `60 s`) before cancelling instead of sleeping `600 ms` and gives the timeout subtest `3 s`; `test_sec5_hardened_runner` (`crates/worker/tests/test_sec5_hardened_runner.rs`) and `crates/worker/tests/common/mod.rs` replace `< 1 s` wall-clock assertions and `1–2 s` / `15 s` fixed waits with `60 s` condition waits, check pipe EOF without the drain note under `pipe_drain_grace = 10 s`, treat `ProcessStatus::Dead` as dead alongside `Zombie`, and retry `EINTR` in Linux `kill_cgroup_leaf` and `kill_escaped_by_env` (`crates/worker/src/process_tree.rs`). Both failed `1/5` in workspace Run 5 on macOS (and TEST-65 failed on `ubuntu-latest` in CI run 44525741499); on 10-core Apple Silicon macOS under `6` busy loops, `TEST-64` passed `20/20` before (`62.54 s`, `2.04–4.11 s`) and `20/20` after (`86.09 s`, `3.45–5.45 s`), and `TEST-65` (`test_sec5_hardened_runner`) passed `20/20` before (`84.62 s`, `3.03–6.03 s`) and `20/20` after (`76.26 s`, `3.02–4.08 s`); Linux verification (`sec5 hardened runner (ubuntu-latest)` and `workspace tests (ubuntu-latest)`) is covered by GitHub Actions CI because Docker is not installed on this Mac.
- 2026-11-19: TEST-61 Partial (pull request 392, open): not reproduced on macOS in 140 targeted runs (`0/50` alone unloaded, `0/50` alone under 6 busy loops, `0/20` full `test_feat3_os_isolation` unloaded, `0/20` loaded) plus `5/5` full loaded workspace runs; proved `BUG-33`'s `close_open_fds_macos` runs solely in the detached grandchild's descriptor table and passes 128 concurrent multithreaded piped-stdout spawns; added `PreparedUnix::drop` lifeline dismissal, `capture.rs` read-error warning, and `TaskResult` diagnostics across `mod macos` (and Linux signal) control assertions (`20/20` post-fix loaded loops each on `process_tree::tests` and the hard-link test).
- 2026-11-19: TEST-26 Partial (pull request 382, open, [design 0065](design/0065-large-transfer-and-long-run-tests.md) D4.2): added scheduled (`17 3 * * 1`) and `workflow_dispatch` `endurance` job on `ubuntu-latest` to `.github/workflows/ci.yml` (`T1` `1 GiB`, `T2` `20,000` files, `T4`, `T6`, `T7`, `T8`, and `45m` soak, uploading `endurance-records`; pinned action commits; static check in `tests/test_endurance_harness.py`); stays Partial until green on two scheduled runs.
- 2026-11-19: TEST-67 Implemented (pull request 394, open; text in the archive): confirmed both `agent bridge` CI flakes are in `tests/test_campaign_driver.py` rather than `benchmarks/campaigns/driver.py`, replaced shared `open("a")` log appends with per-invocation atomic directory files (`FAKE_OXIDESWARM_LOG_DIR`, `ts_ns` + `pid` + `uuid4`) sorted chronologically by `read_fake_cli_logs`, raised `--submit-timeout-secs` in `test_timeout_records_failed_and_cancels_task` from `0.2` to `5` (keeping `u002`'s `sleep_secs: 30.0`, 6x the watchdog, because Windows `proc.kill()` ends only `.cmd` wrappers and not child processes holding pipes), and raised `test_interrupt_records_interrupted_cancels_and_resumes` waits/sleeps to `60.0 s` / `600.0 s` with full attempt diagnostics; 20-run loaded loops under 6 busy loops on Apple M5 passed `20/20` before (`74.61 s`, `3.64–3.84 s`) and `20/20` after (`173.79 s`, `8.52–9.21 s`).
- 2026-11-19: TEST-25 stays Partial (remote-worker mode, pull request 395, open, [design 0065](design/0065-large-transfer-and-long-run-tests.md) D4.3): added `benchmarks/endurance/remote_soak.py`, `endurance.py soak --master-only`, and `worker-agent` (`--link lan-tcp|loopback`, `--orphan-timeout 15m`) with out-of-band `--secret-file` (`ClusterSecret::load_file`-compatible hex parsing + permission warnings) and hardened mutual HMAC-SHA256 control auth (300 s clock/nonce window, `req_nonce` + `run_id` response binding, `cmd_id` dedupe, `30 s` timeout + `8`-slot `503` cap, `1 MiB` reply cap, settings & `instance_id` validation), per-worker `ThrottleProxy`, remote sample/disk/clean-stop merging with worker-labeled `leftover_pids` and missing-evidence failure guarantees, `README.md` D4.3 docs, and loopback unit/E2E tests in `tests/test_endurance_harness.py` (item stays Partial until the 24-hour soak record lands).
- 2026-11-19: TEST-79 Implemented (pull request 401 (open); text in the archive): in `crates/worker/tests/scale1_simulated_worker.rs`, added `TEST_WAIT_TIMEOUT = 60 s` and widened registration (`20 s`), 200-task burst `recv_msg` (`5 s`), reconnection (`20 s`), post-reconnect `recv_msg` (`15 s`), `wrapped_idle.read` (`2 s`), and shared `timeout_at` worker-shutdown drain (`15 s`) deadlines to `60 s` plus non-timeout `builtin_task` limits (`30 s` -> `60 s`; cancel `shared_delay_nanos` -> `60 s` / `builtin_task(false, 120)`) while keeping the `1 s` `EXIT_CODE_TIMEOUT` check; 20-run loaded loops under 6 busy loops on Apple M5 passed `20/20` before (`37.29 s`, `1.72–3.59 s`, expected `0/20` since the `5 s` flake occurred on a 12-thread Windows laptop) and `20/20` after (`35.51 s`, `1.70–1.85 s`; single run `3/3` in `1.64 s`).
- 2026-11-19: TEST-78 Implemented (pull request 400 (open); text in the archive): in `tests/rendezvous_discovery_e2e.rs`, added `TEST_WAIT_TIMEOUT = 60 s` and `run_with_timeout_with_logs` (draining child `stdout`/`stderr` in background reader threads and dumping child output plus `Rendezvous`/`Master`/`Worker` logs on timeout without blocking on inherited grandchild pipe handles), and widened `wait_for_port_file` (`10 s`/`15 s` -> `60 s`), registration deadline (`30 s` -> `60 s`), `run_with_timeout` CLI waits (`10–20 s` -> `60 s`), and `discover_master_rendezvous` checks (`1–2 s` -> `60 s`); 20-run loaded loops under 6 busy loops on Apple M5 passed `20/20` before (`195.42 s`, `9.54–11.58 s`, expected `0/20` since the `20 s` timeout flake occurred on a 12-thread Windows laptop) and `20/20` after (`193.82 s`, `9.39–10.00 s`; single run `3/3` in `9.16 s`).
- 2026-11-19: TEST-74 Implemented (pull request 398, open; text in the archive): in `tests/m5_challenger_2_stress.rs`, repaired crash injection where `.find(...)` over `list_tasks` `HashMap` order could match a `Completed` map task on `w1` instead of a `Running` reduce task (polling up to `60 s` to crash whichever worker `w1`/`w2` holds the `Running` map/reduce task with `task_summary` diagnostics), protected against the `60 s` idle stall (stalled task unknown; two consecutive `~67.4 s` local runs point to a load burst / 85 % CPU backpressure) via `TEST-54` `MR_WAIT = 180 s` / `540 s` MapReduce timeouts with `queue_stats` diagnostics, asserted `tasks.len() == 7` (2 map + 5 reduce, no map recomputation) and `>= 1` `Completed` task with `failover_count >= 1` on the surviving worker, widened `wait_for_workers` (`5 s` -> `60 s`), and added `TEST-20` worker config flags in `spawn_test_worker`; reproduced `2/20` failures before at `:623:10` (`252.31 s`, `4.97–67.79 s`) and passed `20/20` after (`74.45 s`, `3.61–3.86 s`; single run `11/11` in `3.51 s`) under 6 busy loops on Apple M5.
- 2026-11-19: TEST-77 Implemented (pull request 399 (open); text in the archive): in `tests/e2e_cluster.rs`, added `TEST_WAIT_TIMEOUT = 60 s`, floored `wait_for_workers`, `submit_and_wait`, and `poll_until` at `60 s`, widened direct `wait_task` (`5–15 s` -> `60 s`), cancellation target sleeps (`120 s`/`180 s`), `2–3 s` deadlines, MapReduce specs (`180 s`), and non-timeout `TaskRequirements` (`10–30 s` -> `60 s`) while preserving `elapsed >= 250 ms` serial throttling in `test_tier2_bva_max_concurrency_limit_throttles_worker` and the `1 s` timeout test, and added `TEST-20` no-GPU/no-Blender/no-CUDA/no-portal flags in `TestCluster::spawn_worker` and the concurrency test; 20-run loaded loops under 6 busy loops on Apple M5 passed `20/20` before (`162.16 s`, `7.52–9.50 s`, expected `0/20` since the `5 s` flake occurred on a 12-thread Windows laptop) and `20/20` after (`63.93 s`, `2.99–3.38 s`).
- 2026-11-19: TEST-73 Implemented (pull request 397, open; text in the archive): in `tests/m4_scheduling.rs`, replaced the `< 800 ms` / `< 1200 ms` parallel-batch wall-clock cap in `test_m4_parallel_batch_spread_scheduling` with a cross-platform `started_*`/`release` barrier proving `>= 3` concurrent running tasks within `60 s` (keeping 3-worker spread assertions and printing both timings), dropped the `< 1.5 s` cancellation wall-clock check in `test_m4_in_flight_task_cancellation` (`sleep 120`, printing `cancel_duration`), gated failover retry disconnect on markers instead of `sleep 0.8`, and widened registration, worker disconnect, `wait_task`, and task timeouts to `TEST_WAIT_TIMEOUT = 60 s` (`wait_for_workers` / `wait_for_task_running` diagnostics); 20-run loaded loops under 6 busy loops on Apple M5 passed `20/20` before (`53.70 s`, `2.56–3.88 s`, expected `0/20` since the flake occurred on a 12-thread Windows laptop) and `20/20` after (`34.18 s`, `1.60–1.81 s`).
- 2026-11-19: TEST-68 Implemented (pull request 396, open; text in the archive): raised fixed `3–8 s` waits (`wait_for`, `wait_task`) and `5–15 s` task timeouts to `60 s` (`TEST_WAIT_TIMEOUT`, shared `wait_for_workers` dumping observed worker statuses on failure) in `tests/gpu_wgpu_compute_test.rs` (`test_e2e_cluster_gpu_task_distribution` and `test_adversarial_scheduling_isolation_mixed_cluster`), kept every strict routing check and the `500 ms` `Queued` negative check, and re-verified `stranded_id` stays `Queued` after `quick_cpu` completes on a free CPU worker; compiles with `--features gpu-wgpu` and passed `20/20` (`97.83 s`, `4.71–6.37 s`) before and `20/20` (`95.01 s`, `4.69–4.91 s`) after under 6 busy loops on Apple M5.
- 2026-11-20: TEST-80 Implemented (pull request 402 (open); text in the archive): in `crates/worker/tests/test_sec5_hardened_runner.rs` (`test_bug10_3d_and_blender_refuse_oversized_sparse_output_without_reading`), dropped both `elapsed < 5 s` wall-clock upper bounds (logging elapsed times instead), kept the metadata-refusal structural checks (`"is {sparse_bytes} bytes"`, `!"is more than"`, `asset_bytes.is_none()`), and raised the `BlenderRigProvider::execute_rigging` timeout from `15 s` to `60 s`; `--features 3d` 20-run loaded loops under 6 busy loops on Apple M5 passed `20/20` before (`12.88 s`, `0.54–1.91 s`) and `20/20` after (`11.47 s`, `0.54–0.61 s`; single full binary `28/28` in `2.83 s`).
- 2026-11-20: TEST-69 added and Partial (pull request 403, open; text in the archive): hardened five Windows AppContainer isolation tests in `crates/worker/tests/test_feat3_os_isolation.rs` (`mod windows`) against CPU starvation using `WIN_WAIT_TIMEOUT = 60 s`, `wait_for_barrier` with `AtomicBool` early-exit detection and `format_result_diag`, `GO_SEEN` barrier confirmation in `test_concurrent_tasks_under_fs_cannot_read_or_list_each_others_sandboxes`, `ChildKillGuard` + stdout `"READY"` pipe synchronization, `30 s` `DeleteAppContainerProfile` cleanup polling, and `90 s` `win_task` budgets on barrier-coordinated tests (`5/5` failures of `test_attack_junctions_and_hardlinks_inside_sandbox_cannot_expose_denied_secret` during full loaded workspace runs under `6` busy loops; pre-shutdown `20/20` passed before [`150.03–169.37 s`, median `154.22 s`] and `20/20` passed after [`148.63–157.44 s`, median `151.07 s`] in isolated `--test-threads=1` runs under `4` busy loops with `RUSTY_GRID_REQUIRE_APPCONTAINER=1`, plus pre-shutdown `clippy`; rebased post-restart onto `8513b79` and verified `1/1` [`31 passed`, `211.33 s`] with `RUSTY_GRID_REQUIRE_APPCONTAINER=1 --test-threads=1`, then merged `origin/master` `fd0df6a` and added `GO_SEEN` [verified by `windows-latest` CI; local `1/1` check to follow once free RAM `>= 6 GiB`]). Remains `Partial` because the failing full loaded configuration under `6` busy loops crashed this laptop twice and was not re-run here (the fix was looped only as this binary alone under `4` busy loops, where the old code also passed); confirmation in the failing configuration runs on `agent-win` after its 24-hour soak.
- 2026-11-20: TEST-81 Implemented (pull request 404, open; text in the archive): confirmed with a temporary debug master log under 6 busy loops plus concurrent `cargo test -p rusty_grid_cli` that `SchedulerConfig::max_host_cpu_pct` (`85.0`) holds workers back (`51` `DEBUG` lines logging `max_host_cpu_pct=85.0`, `cpu_usage_pct=99.60392`, stalling the 3rd submit after `5 s`; removed per review and replaced by `SCHED-5` for the product behavior), added `SchedulerConfig::with_max_host_cpu_pct` and `SchedulerConfig::without_host_cpu_backpressure` in `crates/master/src/scheduler.rs`, and opted `57` non-backpressure test files out (`without_host_cpu_backpressure()` / `--max-host-cpu-pct 100`) while keeping production default `85.0` and all backpressure/config tests unchanged; `blob_transfer_e2e` 20-run loaded loops passed `20/20` before (`576.66 s`, `26.18–36.63 s`; reproduced in Q80 workspace Run 2) and `20/20` after (`627.62 s`, `29.01–33.98 s`), and the full workspace suite passed (`137` binaries, `2,228 passed; 0 failed; 5 ignored`).
- 2026-11-20: Added SCHED-5 (Planned, Out): tell the user why a queued task waits when every eligible worker is above `max_host_cpu_pct` (open question from TEST-81, with PR 404 review inputs: `AllEligibleWorkersSaturated` skips only, connected workers only, once per change of the busy-worker set; visible form to be decided in a design record).
- 2026-11-20: TEST-82 Implemented (pull request 405 (open); text in the archive): replaced `24` wall-clock upper bounds across `rusty_grid_worker` (keeping `4` release-only `!cfg!(debug_assertions)` SLAs untouched and skipping `3` hits in `worker_connection_lifecycle` [TEST-76] and `mod windows` [TEST-69]) and bounded all `3` status-query `recv_msg` awaits in `crates/worker/tests/scale1_simulated_worker.rs` (`:268`, `:313`, `:343`) by the remaining `TEST_WAIT_TIMEOUT` budget; verified `cargo fmt --all -- --check`, workspace + worker `--features 3d,gpu-wgpu` clippy (`-D warnings`), and `20/20` loaded runs under 6 CPU busy loops across all 7 touched binaries (plus `--features gpu-wgpu` `wgpu_engine`).
- 2026-11-20: TEST-83 Implemented (pull request 406, open; text in the archive): replaced all `36` audited Category 1 wall-clock upper bounds plus `4` adjacent upper bounds across `18` files / `15` binaries in `rusty_grid_core` (`lib`, `m1_3d_adversarial_stress`, `m1_stress_challenge`) and `rusty_grid_master` (`lib`, `cluster_auth_e2e`, `m10_streaming_stress`, `m2_challenger_2_stress`, `m2_stress_challenge`, `m4_challenger_2_stress`, `m9_stress_challenge_2`, `master_limits_and_scheduling`, `master_quic_limits`, `test_challenger_m4_scheduler_runner`, `worker_crash_rescheduling_test`, `zero_copy_quic_test`), skipping `m2_challenger_1_stress` (`TEST-70`), `m4_challenger_1_stress` (`TEST-71`), and `master_restart_recovery` (`TEST-75`) as instructed, with `0` `!cfg!(debug_assertions)` release-only SLAs in `core`/`master`/`tests`; replaced proof proxies with structural checks (`mapreduce`, `recovery_tests`, `scheduler`, QUIC flow-control pause in `m2_challenger_2_stress` and `zero_copy_quic_test`, Slowloris `try_read` `WouldBlock` + `120 s` malformed handshake in `m2_stress_challenge`, `first.close_reason().is_none()` in `master_quic_limits`), removed `1000`/`5000 msg/s` throughput floors in `m1_stress_challenge`, fixed the raw-worker `AssignTask`/reaper race in `worker_crash_rescheduling_test` and `m9_stress_challenge_2` (`ReaperConfig(50 ms, 1 s)`, heartbeating until `AssignTask` under a `60 s` `select!` guard, keeping `(writer, reader)` open until `wait_task` resolves), and widened hang guards to `60 s` (and inner sleep targets to `120 s`); `5` cheap targeted before-loops passed `20/20` on `f485533e` (expensive full-binary before-loops skipped), and all `15` touched binaries passed `20/20` after under 6 Python CPU busy loops on Apple M5 with private `HOME` (`core --lib` `165.40 s`, `m1_3d_adversarial_stress` `3640.83 s`, `m1_stress_challenge` `48.74 s`, `master --lib` `485.30 s`, `cluster_auth_e2e` `62.43 s`, `m10_streaming_stress` `18.92 s`, `m2_challenger_2_stress` `22.97 s`, `m2_stress_challenge` `211.20 s`, `m4_challenger_2_stress` `103.60 s`, `m9_stress_challenge_2` `48.16 s`, `master_limits_and_scheduling` `87.71 s`, `master_quic_limits` `73.76 s`, `test_challenger_m4_scheduler_runner` `10.05 s`, `worker_crash_rescheduling_test` `50.04 s`, `zero_copy_quic_test` `20.48 s`).
- 2026-11-20: BUG-35 Implemented (pull request 409, open; text in the archive): added 100%-safe `rusty_grid_core::process_spawn` holding a macOS-only process-wide `Mutex<()>` strictly across descriptor creation and `Command::spawn()` (bypassed on Linux `pipe2(O_CLOEXEC)` and Windows), replaced `crates/worker/src/process_tree.rs`'s private `SPAWN_LOCK`, and routed all runtime spawn sites in `crates/core/src/capabilities.rs` (`run_command_bounded`), `crates/worker/src/process_tree.rs`, `crates/worker/src/gen3d/runner.rs` (`probe_python`), `crates/worker/src/isolation/macos.rs` (`probe`), `crates/agent_mesh/src/executor.rs` (`execute_shell`), `crates/cli/src/mode_cli/{dev,test,doc}.rs`, and `crates/cli/tests/test_cli_cancel_and_result.rs`; the macOS gate-ordering regression test `test_macos_concurrent_spawns_do_not_inherit_unrelated_pipes` failed `4/5` loaded runs without the lock and passed `20/20` under 6 CPU busy loops (`106.18 s`) alongside `test_cli_cancel_and_result` (`20/20` in `60.65 s`) and full `cargo test --workspace --locked` on macOS (`0` failed, `2,230` passed across all workspace crates, `5` upstream `#[ignore]`d).
- 2026-11-20: TEST-25 Partial (branch `win/test-25-24h-soak-record`, [design 0065](design/0065-large-transfer-and-long-run-tests.md)): committed `22.73 h` (`81,826.46 s`, stopped early at owner decision with ~`1.27 h` left) Windows `x86_64` loopback soak record `benchmarks/endurance/results/2026-11-19-soak-24h-loopback-windows-amd64-intel-core-i5-14600kf.json` on `rusty-grid 0.4.4` (`cfb0679`), assembled from preserved logs, pre-stop status (`pending=0`, `running=0`), `/api/tasks`, periodic snapshots, and idle disk/state captures: `63,059` unique master-logged task results across `12` master generations and `71` worker logs (`61,642` `exit_code=0`, `1,360` `exit_code=130`, `57` `exit_code=124` 60 s watchdog timeouts clustered in `06:30–06:31Z` [`9`] and `10:33–11:55Z` [`48`] during `25–52 s` log gaps), `0` duplicates, `0` log-level `ERROR`/panics, `112` failover sweeps, `27` orphan requeues; idle `master-blobs` (`4,244,637,442 B`), worker caches (`<= 2,105,542,715 B`), `0` `.part`/`.tmp`/`.locks` leftovers, runtime `journal.bin` compaction (`2,104,993 -> 54,043 B`), and `0` leftover processes; in-memory `TaskLedger` SHA-256 verification, 60 s `BackgroundSampler` means, continuous `probe_samples` p99, and `fault_events_log` marked `not_evaluated_due_to_early_stop`. Stays Partial pending the 3-machine run.
- 2026-11-20: TEST-84 Implemented (pull request 407, open; text in the archive): replaced all `19` audited Category 1 wall-clock upper bounds across `12` files / `12` binaries in `agent_mesh` (`lib`, `adversarial_challenge`), `rusty_grid_android_bridge` (`lib`, `m5a_challenger_2_stress`, `mobile_coordination_test`), `rusty_grid_cli` (`mcp_server_e2e`, `test_cli_cancel_and_result`, `test_m2_identity_scripts`, `test_mcp_concurrent_and_deadlines`, `test_p2p_key_persistence`), and Python tests (`tests/test_agent_bridge.py`, `tests/test_sec6_mesh_sandbox.py`), with `0` `!cfg!(debug_assertions)` release-only SLAs in those crates or scripts; replaced proof proxies with structural checks (`drain_finished` in `android_bridge`, `Cancelled` queue state in `test_cli_cancel_and_result`, `release.gate` + `ReleaseOnDrop` release-gated evacuation tasks with `evacuation_count == 1`/`2` + `ReaperConfig(1 s, 120 s)` in `m5a_challenger_2_stress` and `mobile_coordination_test`, `watch_*.lock` + `first.poll() is None` in `test_agent_bridge.py`), replaced the dead `"RustyGrid Worker started"` wait in `test_p2p_key_persistence` with `saw_warn` + `saw_dialing` (keeping a `2 s` post-dial window), preserved `>= 900 ms` / `>= 950 ms` `1 s` lower bounds (`30 s` `task_result` guard), renamed `test_worker_auto_reconnect_preserves_identity` and `test_fast_evacuation_without_task_loss`, and widened hang guards to `60 s` (`120 s` inner sleeps); `5` cheap targeted before-loops passed `20/20` on `origin/master` (`e31b69e3`), and all `12` touched binaries passed `20/20` after (including post-review re-runs of the 5 review-updated binaries) under 6 Python CPU busy loops on Apple M5 with private `HOME` (`agent_mesh --lib` `53.26 s`, `adversarial_challenge` `38.18 s`, `android_bridge --lib` `91.60 s`, `m5a_challenger_2_stress` `62.05 s`, `mobile_coordination_test` `1045.91 s`, `mcp_server_e2e` `75.44 s`, `test_cli_cancel_and_result` `59.86 s`, `test_m2_identity_scripts` `32.13 s`, `test_mcp_concurrent_and_deadlines` `160.00 s`, `test_p2p_key_persistence` `84.91 s`, `test_agent_bridge.py` `1121.88 s`, `test_sec6_mesh_sandbox.py` `192.31 s`).
- 2026-11-22: LV-14 Partial ([design 0058](design/0058-lasting-value.md)): implemented steps 1–3, 5, and 6 (added `GOVERNANCE.md`, `CODE_OF_CONDUCT.md` [Contributor Covenant 2.1 with private reporting via `docs/SECURITY.md`], `"How this project is built"` in `README.md`, links in `README.md`/`CONTRIBUTING.md`/`docs/README.md`, and removed the root `LICENSE` pointer file while keeping `LICENSE-MIT` and `LICENSE-APACHE` and updating `.github/workflows/release.yml`). Post-merge owner checks remain: verify `gh api repos/DuongNAD/OxideSwarm --jq .license.spdx_id` (restore `LICENSE` if GitHub still reports `NOASSERTION`) and add `.github/FUNDING.yml` if a sponsorship account is named.
- 2026-11-21: FEAT-9 Implemented (default of D6; text in the archive): updated `PROJECT.md` and `README.md` (alongside `docs/reference.md`) to state explicitly that built-in `GpuCompute` is benchmark only (seeded matrix multiplication; no user WGSL kernels) while user GPU workloads run as `Command` tasks (`docs/guides/gpu-workloads.md`), alongside `FEAT-9a` VRAM accounting (pull request 232, [design 0068](design/0068-task-vram-accounting.md)).
- 2026-11-21: Recounted `docs/BACKLOG.md` Index summary header from the rows after `TEST-84`, `APP-6`, and `FEAT-9` Implemented: 247 items, 172 Implemented, 21 Partial, 54 Planned, 0 Design only; 25 open items are In and 50 are Out (`TEST-56` keeps `Line` `In` while pull request 361 is marked open).
- 2026-11-21: LV-10 Partial (steps 1–3, [design 0058](design/0058-lasting-value.md)): added `CITATION.cff` (CFF 1.2.0, `version: "0.4.4"`, `MIT` / `Apache-2.0`, `"The OxideSwarm Authors"`), stdlib metadata/version-sync test in `tests/test_m1_challenger_hygiene.py`, and `"How to cite"` in `README.md`; step 4 (Zenodo DOI) stays with the owner.
- 2026-11-21: PROTO-5 Partial ([design 0083](design/0083-one-version-window.md)): pinned `PREVIOUS_PROTOCOL_RELEASE: v0.3.0` alongside the newest release in `.github/workflows/ci.yml` `release-skew` with per-tag directory isolation, added `--release-tag` to `scripts/release_skew.py`, added CLI and static CI workflow tests in `tests/test_release_skew.py`, and updated `CLAUDE.md` and `docs/reference.md`; stays Partial awaiting live GitHub pull request CI run of `release skew (ubuntu-latest)` showing the `v0.3.0` table row.
- 2026-11-21: Recounted `docs/BACKLOG.md` Index summary header after `LV-10` and `PROTO-5` Partial: 247 items, 172 Implemented, 23 Partial, 52 Planned, 0 Design only; 25 open items are In and 50 are Out.
- 2026-11-21: ENROLL-1d Partial (API/UI/tests/docs complete; [design 0051](design/0051-machine-identity-and-invites.md)): wired `MasterAuthContext` and `WaiterMap` onto `MasterHandle` and `WebUiState`; added `MemberConnections::list_active`, `revoke_member_with_teardown` reuse, `AuthScope::Admin` enforcement on all `/api/members*` and `/api/invites*` routes (`crates/master/src/auth.rs`), `Method::DELETE` CORS preflight, and `crates/master/src/web_ui/members.rs`; added XSS-safe `Members` tab to `crates/master/src/dashboard.html`; expanded `tests/dashboard_api_test.rs` and `tests/dashboard_security_test.rs`; updated `docs/reference.md`, `docs/guides/add-a-machine.md`, `docs/SECURITY.md`, `README.md`, and `design/0051`. `ENROLL-1` remains `Partial` pending `ENROLL-1c` step 2 (store format change) and the recorded live two-network `--p2p` run.
- 2026-11-21: SCHED-5 Implemented ([design 0099](design/0099-scheduler-backpressure-visibility.md); text in the archive) and SCHED-4c / SCHED-4d implemented ([design 0060](design/0060-speed-aware-placement.md)): `WorkloadScheduler::schedule_batch` now emits a transition-triggered `warn!` once per change of the connected, free-slotted, CPU-busy worker set when tasks skip with `AllEligibleWorkersSaturated` (clearing silently at `info!` without `"saturated"` on recovery and ignoring `Disconnected` workers and non-`AllEligibleWorkersSaturated` skips); `crates/core/src/placement.rs` reserves `opt:` (`opt:repeatable`) and `speed:` (`speed:<factor>`) without bumping `PROTOCOL_VERSION_CURRENT` (`10`) or `STORE_FORMAT_VERSION` (`4`); CLI `--repeatable` / MCP `repeatable`, in-memory `SpeculativeAttempt` + sibling cancellation/failure tolerance in `TaskQueue`, and bounded `(total_cluster_slots / 10).max(1)` straggler re-run in `crates/master/src/reaper.rs` complete `SCHED-4c`; `SpeedBook::relative_speed_factors`, `WorkerRegistry::list_all_workers` `speed:<factor>` tags, `workers --json` `"speed"`, `WorkerUiInfo::speed_factor`, and `.badge-speed` / `#mSpeed` in `dashboard.html` complete `SCHED-4d`. `SCHED-4` remains `Partial` (`Out`) pending a dated live two-machine hardware batch (`<= 1.5x` the fast machine's own time).
- 2026-11-21: Recounted `docs/BACKLOG.md` Index summary header after `SCHED-5` Implemented: 247 items, 173 Implemented, 23 Partial, 51 Planned, 0 Design only; 25 open items are In and 49 are Out.
- 2026-11-22: TEST-61 Partial (Wave 2 M1 verification of merged pull request 392 / `a7ce9e9d`): verified `154/154` sequential, parallel, and 1,150-FD macOS hard-link isolation runs (`0` empty-stdout flakes), `process_tree::tests` (`0` orphans), `test_feat3_os_isolation` (`28/28` + `1` ignored), and `tests/test_wave2_e2e.py` (`F1` + Tiers 3–4); removed `(open)` marker and kept `Partial | In` awaiting owner closure decision.
- 2026-11-22: TEST-41 Partial (pull requests 359 and 363 merged; Wave 2 M1 commit `09c3accd`): closed three remaining shutdown/durability race gaps (`durability_failed` ack gating across all `apply_task_result_inner` branches, `farewell = None` on `MasterMessage::Shutdown`, and `WorkerSession::run` entry `shutdown_rx` check + `ActiveLanes::send_shutdown_and_flush` + `biased;` accept polling), verified with `RV158_ZERO=1 RV158_ROUNDS=48` (`48/48` `ran_twice=0`), Gap 1–3 deterministic tests, and `tests/test_wave2_e2e.py` (`F2` + Tiers 3–4); kept `Partial | In` awaiting owner closure decision.
- 2026-11-22: AX-1 Partial ([design 0101](design/0101-matrix-fanout.md), commits `0e13d69d`, `58c41543`, `36a2d647`): implemented client-side matrix fan-out across `oxideswarm submit --matrix` and MCP `submit` on Protocol 10 / Store v4 (`crates/cli/src/matrix.rs`, `cli_app/submit.rs`, `mcp.rs`, `mcp/submit.rs`, `mcp/submit_matrix.rs`, `safe_deadline` / `safe_std_deadline` in `mcp/task_result.rs` and `doctor.rs`, `ensure_non_symlink_cell_dir` across CLI and MCP), verified by `crates/cli/tests/test_ax1_matrix.rs` (`9/9`) and `tests/test_wave2_e2e.py` (`F3`, `F4`, Tiers 3–4); kept `Partial | In` awaiting the external live 3-OS MCP call record.
- 2026-11-22: FEAT-5 Implemented ([design 0102](design/0102-process-task-checkpoints.md), commits `a8a51357`, `06302c06`, `27cf8453`; text moved to archive): implemented `OXCP1\x01` in-band checkpoints (`12 MiB` / `4096` files), `$OXIDESWARM_CHECKPOINT_DIR`, `--output` / `expected_outputs` exclusion with `fold_blob_path` Unicode APFS equivalence, `PinnedDir` `openat`/`O_NOFOLLOW` traversal, pre-spawn `S + 1` restore, periodic + cancel/timeout emission, and `2 s` graceful shutdown drain on Protocol 10 / Store v4, verified by `test_feat5_process_checkpoints` (`5/5`), `test_feat5_cli_e2e` (`2/2`), and `tests/test_wave2_e2e.py` (`F5` + Tiers 3–4).
- 2026-11-22: MESH-2 Implemented (commits `ea3b5e0c`, `85a53f71`, `36a2d647`; text moved to archive): implemented `agent-mesh node --inbox-dir` with mandatory SHA-256 verification and atomic persistence (`persist_payload_atomic`), bounded `BoundedPayloadBuffer` and `ChunkReassembler` (configurable `ttl`), `agent-mesh data` ACK/NACK exit codes (`--timeout-ms`, `--payload-file`, `-` stdin), accurate `total_chunks`, live `sysinfo` / `ActiveCommandGuard` telemetry, and honest `/api/nodes` + `/api/status` state, verified by `mesh_data_delivery` (`7/7`), `test_agent_mesh_rust_hub_cross_interop.py` (`5/5`), and `tests/test_wave2_e2e.py` (`F6` + Tiers 3–4).
- 2026-11-22: Wave 2 E2E & CI hardening (commits `ec1c9be8`, `bd7bb644`, `36a2d647`, `3ffa6732`): added 73-test opaque-box suite `tests/test_wave2_e2e.py` (`73/73` PASS) wired into `.github/workflows/ci.yml` on Linux and macOS, plus Tier 5 deadline, symlink, and chunk edge-case hardening.
- 2026-11-22: Recounted `docs/BACKLOG.md` Index summary header from the rows after Wave 2 (`FEAT-5` and `MESH-2` Implemented, `AX-1` Partial, `TEST-41` and `TEST-61` updated): 247 items, 175 Implemented, 24 Partial, 48 Planned, 0 Design only; 25 open items are In and 47 are Out.
- 2026-11-22: AX-2 Partial ([design 0103](design/0103-ax2-sharded-runs.md), branch `prod/backlog-completion-wave3`): implemented `oxideswarm shard` (`--count 1..=256`, 1-based `OX_SHARD_INDEX`/`OX_SHARD_TOTAL`, `ListWorkers` pre-flight, `slots:` SWRR spreading, `--fail-fast`, symlink-safe `--output-dir`, `--junit-out` XML merge, `--build-once` via `Task::inputs`), MCP `shard`, `docs/guides/sharded-runs.md`, and `benchmarks/grid/bench_shard_r2_m1.py`; verified by `shard` unit tests (`11/11`), `crates/cli/tests/test_ax2_shard.rs` (`8/8`, using stub `cargo` for `--build-once`), `mcp_server_e2e` (`9/9`), `test_bench_shard.py` (`6/6`), and single-host loopback record `benchmarks/grid/results/2026-11-22-r2-m1-macos-arm64-apple-m5.json` (`127.0.0.1` on 10-core Apple M5, NOT 3 physical machines: Spike R2 `51.26 %` savings clearing the `30 %` stop rule; Measure M1 `0.5061x` median with `target_met: false` vs `<= 0.50x`). Stays `Partial | In` pending a 3-physical-machine Measure M1 run `<= 0.50x` and live real `cargo-nextest` / cross-`(os, arch)` `--build-once` execution.
- 2026-11-22: MESH-3 Implemented ([design 0104](design/0104-mesh3-remote-master-bridge.md), pull requests 114, 132, branch `prod/backlog-completion-wave3`; text moved to archive): decoupled `AgentGridBridge` behind async `GridBackend` (`InProcessBackend` and `RemoteMasterBackend` directly atop `rusty_grid_core` TCP/P2P + OXS-AUTH v2/v3), added `agent-mesh hub --grid-connect <HOST:PORT>` (`OXIDE_GRID_CONNECT`, `--secret`/`--secret-file`/`--master-key`/`--relay-url`/`--insecure`), live `/api/nodes` `"grid"` `"online"`/`"offline"` status, caller tag preservation and `placement`, upfront `workspace` refusal, strict inline-only `files` (`StagedFile`, zero hub-local disk reads), `outputs` -> SHA-256 `artifacts`, `grid_result`/`grid_cancel`, `AgentMeshClient` helpers, and worker-join documentation; verified by `crates/agent_mesh/tests/grid_remote_master_e2e.rs` (`2/2` with `CARGO_BIN_EXE_agent-mesh` against separately started master and worker), `test_agent_mesh_rust_hub_cross_interop.py` (`5/5`), and `test_agent_mesh_token_auth.py` (`7/7`).
- 2026-11-22: 3D-2 Implemented ([design 0105](design/0105-3d2-vram-blender-routing.md), branch `prod/backlog-completion-wave3`; text moved to archive): wired `TaskView::requires_blender`, `WorkerAttrIndex::blender`, `RegisteredIndex::any_has_blender`, and `SchedulerConfig::required_vram_mb` preset defaults (`2048`/`4096`/`6144` MB for `fast`/`standard`/`high` when `--gpu` or `--quality high` applies on non-`Sdf` `Generative3D`, preserving CPU-only `Sdf` and non-GPU `fast`/`standard` `Auto`/`TripoSr` defaults per `BUG-3`) across `crates/master/src/{queue,worker_index,scheduler,reaper}.rs`, added non-blocking CLI `ListWorkers` preflight warnings in `crates/cli/src/cli_app/submit.rs`, and verified shared `rusty_grid_core::capabilities::resolve_blender_binary` delegation (`crates/worker/src/autorig/blender_provider.rs`), `crates/master/tests/test_3d2_routing.rs` (`4/4`), and `crates/cli/tests/test_3d2_routing.rs` (`4/4` with `--features 3d`).
- 2026-11-22: 3D-3 Implemented ([design 0106](design/0106-3d3-honest-autorig-options.md), branch `prod/backlog-completion-wave3`; text moved to archive): validated `rig_preset` (`biped` 15 joints, `quadruped` 19 joints, `generic` 5 axial joints), `embed_animations` (`idle`, `walk`, `turnaround` with 97 keyframes in both Rust and `engines/autorig/blender_rig.py`), and `preferred_provider` (`None`/`builtin`, `auto`, `blender`, failing explicitly on `"blender"` error/absence) upfront in `TaskSpec::validate()`, worker, and `blender_rig.py`, added magic-byte `.glb`/`.gltf`/`.obj` detection with UTF-8 BOM/whitespace stripping, reported `"OxideSwarm-AutoRig-Blender"` vs `"OxideSwarm-AutoRig-Builtin"` in `TaskResult::device_name` and stdout, and wired task `timeout`, `child_pid`, and cooperative `cancel_rx` / `AtomicBool` stopping (`<= 1 s`) across Blender and Rust `autorig/*` and `gen3d/*` workloads; verified against real Blender 5.2.1 LTS plus `crates/worker/tests/test_3d3_autorig_options.rs` (`10/10`), `test_autorig_pipeline` (`15/15`), and `test_challenger_m3_blender_job_object` (`10/10`).
- 2026-11-22: Recounted `docs/BACKLOG.md` Index summary header from the rows after Wave 3 (`3D-2`, `3D-3`, and `MESH-3` Implemented; `AX-2` Partial): 247 items, 178 Implemented, 24 Partial, 45 Planned, 0 Design only; 25 open items are In and 44 are Out.
- 2026-11-22: Review fixes before merge (pull requests 410, 413 and 414): a members-only master off loopback no longer gives local processes dashboard Admin (SECURITY.md); a revoked member's checkpoint is dropped when its task is promoted to the speculative copy; FEAT-5 D5 to D7 of design 0102 (no checkpoint capture off Unix under `--isolation`, bounded Unix walk, master rate limit and headroom); MESH-2 verified and paced delivery ([design 0107](design/0107-mesh2-verified-delivery.md)); `auto` 3D tasks need no VRAM (design 0105); `prefer:worker=` is soft (design 0103 D7); MESH-3 catalog liveness is cached (design 0104 D5); a master stopped during start-up shuts down cleanly.
- 2026-11-23: TEST-85 added (the Windows `submit --type compile` timeout of 2026-11-20). Stale "(open)" marks removed from the rows of TEST-24, TEST-26, TEST-56, TEST-69, TEST-84 and SEC-16, whose pull requests are merged. The prompts for the remaining stability work are in [guides/stability-0.4.x-handoff.md](guides/stability-0.4.x-handoff.md). The id TEST-85 was not claimed through `agent_bridge.py claim` because the hub on Google Drive timed out; no pull request uses it.
- 2026-11-23: The owner delegated the open decisions to Claude ("làm theo ý bạn"). TEST-23 and TEST-61 closed without a reproduced cause (their loops are recorded, diagnostics stay), SEC-16 closed with no ACL or code change, CI-1 closed with step 2 kept as a standing rule in prompt S5. TEST-41 stays Partial until the loops of prompt S3. Texts moved to the archive.
- 2026-11-23: TEST-85 Partial (pull request 417, branch `win/test-85-compile-timeout`, commit `b0d4058f`): the CI `60` s timeout hit a task that normally runs in under `1` s (`exec_ms` `341–505`, `compile_wall_ms` `523–619` across `20 + 20 + 50` runs on Windows, `14` physical / `20` logical cores), so it looks like a stall rather than a slow build; cause not found. Added a `--timeout-secs 600` hang guard, widened worker registration to `60` s, and printed compile timings in `crates/cli/src/cli_app/runtime_tests.rs`; verified `50/50` (`4` busy loops) + `228/228` `rusty_grid_cli --lib --features gpu-wgpu` + `cargo +1.96.0 clippy`; stays Partial until the cause is found or `windows-latest` stays green through the Q80 streak window. Index recounted: `248` items (`182` Implemented, `21` Partial, `45` Planned; `22` In, `44` Out).
- 2026-11-23: S5 daily CI streak & scheduled `endurance` check (`scripts/ci_push_runs.py --days 7`: `window 2026-11-17 .. 2026-11-24: 107 completed run(s), 24 not green (11 failing test, 9 never acquired, 4 other); 11 run(s) WITH a failing test`): run `44755048283` (`2026-11-20 14:36 UTC`, `27747db`, job `136352453432`, `launcher scripts (macos-latest)`) failed as `never acquired` by runner (not rerun, stale head); run `45054272288` (`2026-11-22 18:17 UTC`, `6a9060b`, job `137305932137`, `workspace tests (macos-latest)`, 3 failing `test_ax2_shard.rs` tests) is already tracked as `TEST-86` in open pull request `418`, restarting the Q80 7-day clean streak at `2026-11-22 18:17 UTC` (earliest clean date `2026-11-29`); subsequent push run `45115961792` (`9800abea`) is `success` and `45134450405` (`8e55dac9`) is still `queued` at `09:15 UTC`; `TEST-26` remains `0/2` green scheduled `endurance` runs (latest schedule run `43859584160` of `2026-11-16` predated PR `382`; re-check after Monday `12:00 UTC`).
- 2026-11-23: TEST-86 added: three `test_ax2_shard` tests stalled for 60 s on `macos-latest` in the `master` run of pull request 415 (2026-11-22 18:38 UTC), which restarts the Q80 streak; the likely cause is the BUG-35 class, so it waits for pull request 409. The wall-clock assertions of `test_ax2_shard.rs` and `test_ax1_matrix.rs` are now printed, and their hang guards are 60 s. BUG-36 added (Out): `shard` and `submit --matrix` share one deadline across the run. Both ids were claimed with `agent_bridge.py claim`.
- 2026-11-23: TEST-41 Partial (pull request 419 (open), S3 Linux part): on Linux (`aarch64`, `10` logical cores, `Linux 7.0.14-linuxkit`, `Debian GNU/Linux 13 (trixie)` in Docker `rust:1.96` on Apple M5 `10` cores, `rustc 1.96.1`) at `9800abea`, `rv158_probe_result_during_master_shutdown_is_lost_and_task_reruns` (`cargo test -p rusty_grid_master --test master_restart_recovery --locked rv158 -- --nocapture`, temp `HOME` per run) passed `200/200` runs (`2,400` rounds, `ran_twice=0` everywhere, `0` failures, `1,633.96 s` total: `100` default-delay `860.33 s` + `100` `RV158_ZERO=1` `773.63 s`) under `4` CPU busy loops inside the container; stays `Partial | In` pending the post-`09c3accd` Windows `200`-run loop.
- 2026-11-23: TEST-41 Partial (Windows 200/200 post-`09c3accd`, pull request 420): hardened `tests/master_restart_recovery.rs` (`120 s` helper/marker/done guards, direct `.NET` calls in `#[cfg(windows)] gated_marker_task`, bounded `done_path` loop + `LogSink` timeout dump), verified `master_restart_recovery` `8/8` (`13.59 s`), and passed `200/200` sequential `rv158` runs (`100` default + `100` `RV158_ZERO=1`, `2,400` rounds, `ran_twice=0`, `2,725.53 s` total) on Windows under 4 Python CPU busy loops at `cfed793d`; stays `Partial | In` pending closure decision.
- 2026-11-23: TEST-69 Implemented (pull requests 403, 421; text in the archive): confirmed on the Windows case PC (`Windows 11 Pro`, `x86_64`, Intel Core i5-14600KF, 14 physical / 20 logical cores, 48 GB RAM, non-elevated, `>= 28 GB` free RAM) at `9800abea` (`crates/worker` unchanged in `8e55dac9`) with `RUSTY_GRID_REQUIRE_APPCONTAINER=1 cargo +1.96.0 test -p rusty_grid_worker --locked` passing `20/20` runs (`427 passed, 0 failed` per run; `136.26–140.33 s`, median `136.60 s`, total `2,737.24 s`) under `6` Python CPU busy loops plus all `6` hardened `mod windows` tests individually (`0.41–5.58 s`). Index recount: 248 items, 183 Implemented, 20 Partial and 45 Planned; 21 open items are In and 44 are Out.
- 2026-11-23: S8 Windows manual checks completed at `8e55dac9` (pull request 422 (open), branch `win/s8-windows-manual-check`, `Intel Core i5-14600KF`, `14` physical / `20` logical cores; [guides/stability-0.4.x-handoff.md](guides/stability-0.4.x-handoff.md#s8-windows-manual-check-record-2026-11-23)): `AX-1`, `FEAT-5` (`--isolation off` failover resume + `--isolation fs` no-capture D5 warning), `ENROLL-1d` (invite/approve/revoke by name & ID prefix with `actor="win-admin"` audit lines), and `MESH-2` (`> 1 MiB` chunked transfer to `scripts/agent_node.py` + `ERR_INBOX_FULL` under `--inbox-max-mb 1`) all passed; `AX-2` passed `shard --count 4` (both workers) and `--fail-fast` with `--build-once --junit-out` skipped (`cargo-nextest` not installed); `0` defects found and `0` new BACKLOG items added (`Index` unchanged).
- 2026-11-23: TEST-89 added (Planned, In): `test_t4_05_concurrent_mixed_vram_blender_builtin_and_cancel_stress` failed on `macos-latest` in the CI of pull request 421 (run `45180089954`) because worker `w-8gb-bl-ok` did not reach `state:connected` within the 15 s deadline of `start_worker`; its host probes alone took 6.3 s. The id was claimed with `agent_bridge.py claim`.
- 2026-11-23: TEST-41 Implemented (pull request 426, text moved to the archive) and TEST-87 added (`Planned | In`, claimed via `claims/item/TEST-87`): TEST-41 "Done when" is met (`200/200` on Linux in pull requests 363 and 419 and on Windows in pull requests 359 and 420 after the fixes of `09c3accd`, plus macOS in pull request 288); cause not reproduced (pull request 282 CI hit never repeated; pull request 288 diagnostics stay in the probe on the owner's delegation); TEST-87 records the `macos-latest` loopback worker portal `AddrInUse` flake in `test_loopback_targeting_worker_portal_binds_loopback_not_all_interfaces` from pull request 419. Index recount: 251 items, 184 Implemented, 19 Partial and 48 Planned; 22 open items are In and 45 are Out.
- 2026-11-23: BUG-35 (pull request 409) merged `origin/master` (`6a9060ba`) at `8d7dc755`, keeping PR 409's design alongside `TEST-84` hardening in `test_cli_cancel_and_result`; audited all production `crates/*/src` spawn sites (`0` unrouted macOS spawns); verified on Apple M5 (10 logical cores, temporary `HOME`) under `6` Python CPU busy loops: `rusty_grid_worker --lib --locked` (`329/329`, `9.31 s`), `test_feat3_os_isolation --locked` (`28/28`, `1` ignored, `27.40 s`), `rusty_grid_core --lib process_spawn --locked` `20/20` (`89.52 s`, `3.70–5.03 s`), and `test_cli_cancel_and_result --locked` `20/20` (`50.80 s`, `2.46–3.21 s`).
- 2026-11-24: TEST-86 Partial (pull request 409, `c165b2c4`): routed all remaining in-process `WorkerClient` CLI `.output()` sites across 6 `crates/cli/tests/` files through `output_std` / `output_tokio` as a prevention (cause not known: pre-change `test_ax2_shard` passed `50/50` at `09d91c60` in `209.8 s`, `3.86–5.53 s`); confirmed `50/50` loaded runs (`6` Python CPU busy loops, `--test-threads 3 --nocapture`) at `c165b2c4` on Apple M5 for both `test_ax2_shard` (`13` tests/run, `3.634–4.645 s`, median `4.219 s`, total `210.840 s`; slowest tt1 test `2.259 s`) and `test_ax1_matrix` (`9` tests/run, `2.331–2.631 s`, median `2.419 s`, total `121.648 s`; slowest tt1 test `1.568 s`).
- 2026-11-24: TEST-92 Implemented (text in the archive): preserved real `RUSTUP_HOME` and `CARGO_HOME` across isolated Python, shell, and Rust E2E harnesses plus `.github/workflows/ci.yml` Wave 2/3 steps (`4252c7bc`) so `rustup` toolchain shims under `RUSTUP_TOOLCHAIN=1.96.0` do not hit 3 s `cargo`/`rustc` probe timeouts when `HOME` is isolated (`0` product or PR #409 files touched); verified full `tests/test_wave2_e2e.py` (`73/73` in `79.564 s`), full `tests/test_wave3_e2e.py` (`63/63` in `88.548 s`), `test_integration.sh` `20/20` worker reg `5.097–6.741 s` (median `5.576 s`) down to `0.726–0.981 s` (median `0.735 s`), and `20/20` medians on `wave2_t1_f1_04` (`10.451 s -> 0.625 s`) and `wave3_t1_3d2_01` (`7.285 s -> 0.611 s`) under 4 busy loops.
- 2026-11-24: TEST-89 Implemented (pull requests 425, 427 (open), branch `mac/test-89-wave3-connect-guard`): cause is "likely a slow runner; not proven" (local runs set/inherited `RUSTUP_HOME`/`CARGO_HOME` and did not hit CI's `3 s` `cargo`/`rustc` probe timeouts, so `0.4–3.2 s` local connect times do not prove what the CI runner did). Step 2 verified with a 20 s TCP proxy holding worker registration (`15.06 s` `TimeoutError` on `27a910ec`, passed at `20.07 s` with `[timing] w-late-proxy connected after 20.07 s` on `8ccf776f`). Raised `start_worker`, `_wait_until`, and 12 marker/start waits from `15 s` to `120 s` hang guards with `[timing]` prints and master log dump; `tests/test_wave3_e2e.py` (63 tests, ~2 min per run: `115.4–122.4 s`) passed `20/20` (`2,369.8 s` total, max connect `3.19 s`) under 4 busy loops on Apple M5 (`10` cores) at `4b87e64b`.
- 2026-11-23: TEST-88 added and made Partial ([design 0108](design/0108-windows-tasks-without-console-windows.md), incident `INC-20261123-001`): Windows tasks, host probes and test helpers run with `CREATE_NO_WINDOW`, the ping tests start `PING.EXE` directly, and `m3_challenger_2_stress` passes `-NoNewWindow`. The Windows loop of "Done when" runs on the case PC.
- 2026-11-23: TEST-88 Implemented (pull request 424): the case PC ran the Windows loop of "Done when" at `012dc68c`: 20/20 runs of `rusty_grid_worker` and 5/5 of `m3_challenger_2_stress` passed with 0 new console windows and 0 leftover processes (master baseline: 11 new `OpenConsole.exe` in one run). INC-20261123-001 closed.
- 2026-11-24: ADOPT-3 Implemented (pull request 431, text moved to the archive): added `scripts/install.sh` (bash 3.2, LF) and `scripts/install.ps1` (Windows PowerShell, CRLF, pure ASCII) with `OXIDESWARM_DOWNLOAD_BASE`, `SHA256SUMS` verification, `gh attestation verify` when authenticated (notice/warning + SHA-256 fallback when `gh` is absent or unauthenticated; review fix), docs (`README.md`, `docs/reference.md`, `docs/design/0059-first-users.md`, `CHANGELOG.md`), `Adopt3StaticChecks` / `InstallShTests` / `InstallPs1Tests` in `tests/test_launcher_scripts.py`, `benchmarks/grid/bench_m15_quickstart.py` (with `GH_CONFIG_DIR` preserved for `install.sh` on Unix under isolated `HOME`; review fix) + `test_bench_m15.py` (`4/4`), the macOS quarantine check (`agent-mac-ag` on Apple Silicon M5 Darwin `27.2.0`: `com.apple.provenance` only, no `com.apple.quarantine`), and M15 records across all three systems (Windows `8.551 s`, macOS `8.727 s`, Linux Docker `1.434 s`).
- 2026-11-24: S5 daily CI streak & scheduled `endurance` check (`scripts/ci_push_runs.py --days 7`: `window 2026-11-17 .. 2026-11-24: 114 completed run(s), 25 not green (11 failing test, 10 never acquired, 4 other); 11 run(s) WITH a failing test`): seven consecutive completed `master` push runs since `45054272288` (`2026-11-22 18:17 UTC`, `TEST-86`) had zero failing tests (`45115961792`, `45134450405`, `45165953706`, `45172886853`, `45179919508`, `45225801199`, `45238617497` all `success`), and `45250047708` (`2026-11-23 19:32 UTC`, `c0232e2b`, job `137956953506`, `launcher scripts (macos-latest)`) ended `never acquired` (stale head, not rerun), but push run `45261621774` (`2026-11-23 20:39 UTC`, `720106d8`, pull request `426`) failed in `workspace tests (macos-latest)` (`137997584352`) at `tests/m2_challenger_1_stress.rs:472` (`test_quic_stream_multiplexing_5mb_saturation_and_heartbeat_isolation`: `avg_latency=73.508552ms` vs `< 50 ms`, `launcher scripts (macos-latest)` and `gpu-wgpu (macos-latest)` still queued), filed as `TEST-93` (pull request `432`), resetting the Q80 clean streak from `2026-11-23 21:35 UTC`; scheduled run `45180525786` (`2026-11-23 13:05 UTC`, `edd82f64`, job `137725714467`, `endurance (loopback)`) failed in step 9 (`soak`, `workspaces-w0` created with mode `0755` instead of `0700`) and is filed as `TEST-90` (pull request `428`; all other scheduled jobs passed); `TEST-26` remains `0/2` green scheduled runs.
- 2026-11-24: TEST-93 added (`Planned | In`, claimed via `claims/item/TEST-93`): `master` push CI run `45261621774` (`720106d8`, pull request 426) failed in `workspace tests (macos-latest)` (`137997584352`) at `tests/m2_challenger_1_stress.rs:472` (`test_quic_stream_multiplexing_5mb_saturation_and_heartbeat_isolation`: `avg_latency=73.508552ms` vs `< 50 ms` wall-clock bound skipped in `TEST-83` under unlanded claim `TEST-70`), resetting the Q80 clean streak from `2026-11-23 21:35 UTC`.
- 2026-11-24: TEST-90 added (`Planned | In`, claimed via `claims/item/TEST-90`): scheduled CI run `45180525786` (`2026-11-23T13:05:51Z`, `edd82f64`), job `endurance (loopback)` (`137725714467`) failed in step 9 (`soak`) because `benchmarks/endurance/endurance.py:2950` creates `workspaces-w0` with `os.makedirs(..., exist_ok=True)` (mode `0755` under default `ubuntu-latest` umask instead of `0700`); `schedule` event does not reset the Q80 push streak, and `TEST-26` remains `0/2` green scheduled runs.
- 2026-11-24: TEST-91 Implemented (pull request 434, branch `win/s9-gpu-stability-record`, claimed via `claims/item/TEST-91`, text moved to the archive): Local S9.1–S9.5 passed on PR #424 head `055ca0c7` [open] on Windows case PC (`NVIDIA GeForce RTX 5060 Ti`, `16311 MiB`, driver `621.24`, `14` physical / `20` logical cores, `rustc 1.96.0`): `443/443` warm-up + `50/50` `RUSTY_GRID_REQUIRE_GPU=1` `rusty_grid_worker --features gpu-wgpu` runs (`96.203–106.968 s`, median `96.757 s`, total `4,891.748 s`), `3 + 3` `gemm_bench` runs (`1024` GPU median `3–4 ms` / CPU `397–401 ms`; `2048` GPU median `19–21 ms` / CPU `3419–3733 ms`), `20/20` loopback `--type gpu --gpu` GEMM (`VERIFIED_OK`), `triposr` `high` placed on `win-gpu` only vs `auto`/`sdf` running on `win-cpu`, and killing `win-gpu` mid-`8192x8192` GEMM requeued without CPU fallback and finished on restarted `win-gpu` (`1143 ms`, `VERIFIED_OK`). Stage B W6 cross-machine verification passed on `720106d8` across Mac lab master + `win-case-lab` (`--isolation fs --gpu --vram-mb 16311 --workspaces --no-portal`) + `mac-lab-worker` + `linux-docker-lab` (`3-worker doctor`: `15/0/0/0`, `C5 GPU probe`: `512x512` in `4 ms`, `67.1 GFLOP/s`; `20/20` `--type gpu --gpu --require-isolation fs` on `win-case-lab` with `VERIFIED_OK`; unpinned `triposr` `high` routed strictly to `win-case-lab`; `sdf` exited `0` in `78 ms`).
- 2026-11-24: TEST-85 Implemented (pull request 417 + pull request 430, branch `win/test-85-windows-50-runs`, text moved to the archive): confirmed `50/50` consecutive passes on clean `origin/master` `720106d8` under `4` Python CPU busy loops on Windows (`14` physical / `20` logical cores, isolated NTFS temp/home, `rustc 1.96.0`; wall `2.34–2.88 s`, median `2.55 s`, total `127.69 s`; `compile_wall_ms` `1078–1532`, median `1247.0`; `exec_ms` `555–667`, median `581.5`), and verified all `14` subsequent `master` push CI runs after `44747726996` (`44755048283` through `45261621774`, including all `8` runs from pull request 417 onward) passed `100%` of `windows-latest` jobs through the Q80 window so far.
- 2026-11-24: LV-4 Implemented (`mac/lv-4-close`, text moved to `docs/BACKLOG-ARCHIVE.md`): audited `origin/master` (`abff2514`) — all `384` non-comment `unsafe` sites (`352` blocks, `32` fns/impl/extern) across `crates/` and `tests/` carry `SAFETY:` / `# Safety` documentation, all `6` workspace member crates inherit `[lints] workspace = true` (`undocumented_unsafe_blocks = "deny"`), `cargo clippy --workspace --all-targets --locked -- -D warnings` passes (`0` warnings), all three `clippy (*)` jobs are required status checks on `master`, and `miri (rusty_grid_core)` passed on `master` push CI (`run 45297098266`, job `138120143503`: `203 passed; 0 failed; 93 ignored` in `491.91 s`). Index recount deferred to stage D (`M9`).
- 2026-11-24: TEST-94 claimed (`claims/item/TEST-94__win__20261124T050706936668Z__0c244bab.json`) and Implemented (`win/test-94-cli-env-lock`): Stage E `E-W3` on Windows (`abff2514`) failed `2/30` runs (`06` and `23`) of `cargo +1.96.0 test --locked -p rusty_grid_cli --lib --features gpu-wgpu` in `test_resolve_no_battery_only_accepts_rusty_grid_no_battery_env_and_not_config_or_aliases` from a parallel env-var race with `cli_app::runtime_tests::test_sched2_max_queue_size_scheduler_policy_wire_codec_timeout_and_p2p_ticket` setting `RUSTY_GRID_WIRE_CODEC=xml`. Added shared `crate::test_env_lock` (`lock_async`, `lock_blocking`, `ScopedEnvVar`) in `crates/cli/src/lib.rs`, serialized all env-mutating and env-reading CLI runtime tests across `cli_app::runtime_tests`, `cli_app::tests`, and `connect.rs`, and verified `50/50` consecutive loaded runs on Windows under `4` CPU busy loops (`229 passed; 0 failed` per run; min `14.547s`, median `14.734s`, max `16.078s`, total `741.984s`); text moved to `docs/BACKLOG-ARCHIVE.md` (index recount deferred to Stage D `M9`).
- 2026-11-24: TEST-87 Implemented (pull request 429, branch `win/test-87-portal-lan-bind`, text moved to the archive): reproduced the `AddrInUse` false failure first, updated `crates/worker/src/client/tests.rs` (`assert_portal_not_listening_on_lan`, keeping the `127.0.0.1` check) to probe `GET /api/status` on `AddrInUse` and fail only on the worker portal JSON body (plus negative control rejecting a live portal); passed `50/50` runs of `cargo +1.96.0 test --locked -p rusty_grid_worker --lib client::tests` under `4` Python CPU busy loops on Windows (`ff832b0e`, `14` physical / `20` logical cores, `83` tests/run, `6.72–7.91 s`, median `6.81 s`, total `342.20 s`) and `50/50` runs under `4` Python CPU busy loops on Apple Silicon M5 macOS (`d3103d30`, `agent-mac-ag`, `10` logical cores, `84` tests/run, `9.52–11.65 s`, median `9.75 s`, total `490.43 s`).
- 2026-11-24: AX-1 Implemented (`mac/ax1-ax2-live-records`, text moved to `docs/BACKLOG-ARCHIVE.md`) via live 3-OS MCP `submit` matrix call (`os=macos,windows,linux` over `--workspace ax1-live-2026-11-24`, `3/3` cells passed in `102.221 s`, `machines = 3`, `0` failed cells); AX-2 updated (`Partial | In`) with the 3-worker LAN TCP + Docker Linux live record `benchmarks/grid/results/2026-11-24-r2-m1-3workers-macos-windows-linux.json` (Spike R2 `27.18 %` savings triggering the `< 30 %` stop rule; Measure M1 `0.6499x` at `--count 3` and `0.5928x` at `--count 6`). Index recount deferred to stage D (`M9`).
- 2026-11-24: TEST-24 Partial updated (`mac/test-24-two-machines`): added Mac loopback missing scenarios (`2026-11-23-loopback-macos-arm64-apple-m5.json`, `T1 8 GiB`/`T2 100k`/`T5`/`T9`, `4/4` PASS) and two-machine `lan-tcp` record (`2026-11-24-lan-tcp-macos-arm64-to-windows-amd64.json`, `T1`–`T9`, `9/9` PASS, `worker_reaped = false` on `T7`); `lan-quic`/`quic-relay` and `Q58` await owner P2P ticket carry (`AGENT_RULES.md` Rule 2) and separate-network routing. Index recount deferred to stage D (`M9`).
- 2026-11-24: TEST-95 added (Planned, In; claim `claims/item/TEST-95__mac-ag__20261124T080206576890Z__34038612.json`): in `tests/test_wave3_e2e.py`, `test_t3_03_build_once_with_fail_fast_cancels_remaining_shards` failed in pull request 432 CI (run `45272824360`, job `138036810990`) with `ValueError: invalid literal for int() with base 10: ''` reading an empty `shard_*.pid` written non-atomically under `--fail-fast`; code fix and 20-run loop wait until after Stage C `S7` (Index header recounted: 259 items, 194 Implemented, 16 Partial and 49 Planned; 20 open items are In and 45 are Out).
- 2026-11-24: Phase 18 added (pull request 368, updating the 2026-11-19 / 2026-11-20 draft against `origin/master`, pull request 442 decisions Q41, Q54, Q60 to Q63 and Q98, Q96 closing Q43, and 3D-2 already Implemented): R21, APP-1 (coding agent first while LIVA is on hold, Q98), R22 (Partial, 1 record from pull request 254), R14 to R18, FEAT-9b, LLM-15 (`368`), and LLM-1 to LLM-14 (`24` rows, all `Line` `Out`; Index header recounted: 282 items, 194 Implemented, 17 Partial and 71 Planned; 19 open items are In and 69 are Out). No item is built before the stability release (`Q80`) and no model item before spike `R21` has a record (`Q54`).
- 2026-11-24: TEST-96 added (Planned, In; claim `claims/item/TEST-96__mac__20261124T132513025277Z__b5050a8f.json`): `agent_mesh` `client::tests::test_corrupt_and_multi_chunk_data_delivery` timed out waiting 5 s for the multi-chunk `DeliveryAck` on master push `016f39c4` (CI run `45349647014`, job `138292591350`, `unit tests (ubuntu-latest)`); root cause (starved runner or lost ACK) and fix wait until after Stage C `S7` (Index header recounted: 285 items, 195 Implemented, 18 Partial and 72 Planned; 21 open items are In and 69 are Out).
- 2026-11-24: TEST-90 Partial (`mac/test-90-soak-dir-0700`, `loop after S7`): added `_ensure_private_dir` (`os.makedirs(..., mode=0o700, exist_ok=True)` plus `os.chmod(..., 0o700)` on POSIX) in `benchmarks/endurance/endurance.py` across `SoakCluster._start_worker_locked` (`sandbox_dirs`, `workspace_dirs`), `SoakCluster._start_master_locked` (`state_dir`, `blob_dir`), `EnduranceCluster` / `RemoteEnduranceCluster` `workdir` & `sandbox_dirs`, and `_isolated_process_env` (`home`, `tmp`, `ox_home`), plus failing-first `test_soak_cluster_creates_0700_dirs_under_0022_umask` in `tests/test_endurance_harness.py` (failed `0o755 != 0o700` under `umask 0o022` before the fix); verified `5/5` sequential passes of `tests/test_endurance_harness.py` (`23` tests/run) and `tests/test_m1_challenger_hygiene.py` (`5/5 OK`); stays `Partial | In` until a Linux `endurance.py soak` smoke run runs after `S7` / in Linux CI.
- 2026-11-24: TEST-95 Partial (`mac/test-95-atomic-pid-writes`, `loop after S7`): added `HarnessAtomicWriteTests` (failing-first check reproduced `ValueError: invalid literal for int() with base 10: ''` on empty `shard_2.pid` and failed on unpatched shims/scripts before fix) and converted all five `.pid`/marker writers in `tests/test_wave3_e2e.py` to same-directory temp-file + atomic rename (`write_text_atomic` with `os.replace` in `install_fake_cargo_nextest` `shard_*.pid` and `install_fake_blender` `PROBE_PID_FILE`/`HANG_PID_FILE`/`HANG_MARKER_FILE`; temp file + `mv -f` in `test_t2_ax2_03`); verified `test_m1_challenger_hygiene.py` (`5/5 OK`) and `20/20` sequential runs of `tests/test_wave3_e2e.py` (`65` tests/run, `84.263–144.108 s`, total `1,901.534 s`, `0` failures, no busy loops during Stage C `S7`); stays `Partial | In` until the `20`-run loaded loop runs after `S7`.
- 2026-11-24: TEST-97 Implemented (`win2/test-97-bridge-drive-scan`, claim `claims/item/TEST-97__win-2__20261124T160534948637Z__7d8bb16c.json`, text moved to `docs/BACKLOG-ARCHIVE.md`): isolated `tests/test_agent_bridge.py` (`use_hub=False`) from scanning real Windows `G:\`/`H:\`/`D:\` Google Drive mounts via `OXIDESWARM_BRIDGE_DISABLE_DRIVE_SCAN`, removed the `G:\` skip guard on `WithoutHub`, added `WithoutHub.test_drive_scan_opt_out_isolates_hub_discovery`, and verified `20/20` sequential runs (`73/73 OK` per run, `0` skipped, `0` Drive claim diffs, `total 2,480.673 s`, median `121.884 s`, `minRAM 4.716 GiB`).
- 2026-11-24: TEST-98 Implemented (`win2/test-98-revoke-worker-scope`, claim `claims/item/TEST-98__win-2__20261124T172506156991Z__f7dbab9d.json`, text moved to `docs/BACKLOG-ARCHIVE.md`): added `OXIDESWARM_REVOKE_WORKER_SCOPE_ROOT` filtering in `windows/revoke-isolation-acls.ps1`, scoped `ps_env` plus added a positive scoped-worker detection test in `tests/test_launcher_scripts.py`, and verified `20/20` sequential runs on Windows alongside live Stage C `S7` (`96` tests / `62` skipped / `0` failures per run; `total 3,452.253 s`, median `168.249 s`, `minRAM 4.523 GiB`).
- 2026-11-24: TEST-96 Partial (`mac/test-96-mesh-multichunk-ack-guard`, `loop after S7`): audited sender `send_envelope`, hub `Outbox::push` / `InflightDataTracker`, and consumer `DataConsumer` / `ChunkReassembler` / `persist_payload_atomic` end to end and confirmed root cause `(a)` (starved CI runner + `spawn_blocking` `file.sync_all()` `fsync` in part 3 delaying `DeliveryAck(data_received_verified)` past `5 s`, not lost/evicted ACKs `(b)` which fail immediately with `RecvError` or `DeliveryNack`); replaced all `3 s` / `5 s` wall-clock windows in `crates/agent_mesh/src/client.rs::test_corrupt_and_multi_chunk_data_delivery` with `60 s` hang guards (`HANG_GUARD` / `HANG_GUARD_MS`) and `[timing]` prints; stays `Partial | In` pending the `200/200` loaded Linux loop (`loop after S7`).
- 2026-11-24: TEST-93 Partial (`win/test-93-quic-heartbeat-structural`): audited all 1,098 lines of `tests/m2_challenger_1_stress.rs` (line 472 `avg_latency < 50 ms` was the sole Category 1 wall-clock upper bound), replaced it in `test_quic_stream_multiplexing_5mb_saturation_and_heartbeat_isolation` with a structural QUIC `STREAM_DATA` flow-control backpressure (`64 KiB` stream receive window, `16 KiB` chunks, paused server sink) + in-order `HeartbeatAck` verification under a `60 s` hang guard and `[timing]` printout, and verified `10/10` sequential Windows passes (`cargo +1.96.0 test --locked -j 4 -p rusty_grid_master --test m2_challenger_1_stress`, no busy loops during Stage C `S7`, `12` passed/`0` failed per run; wall `2.250–3.469 s`, median `2.821 s`, total `27.453 s`; `avg_latency` `677.343–787.493 µs`, `max_latency` `6.8813–8.1431 ms`); `fmt` and `-j 4` `clippy` clean (`0` warnings); stays Partial pending `20/20` loaded runs (`loop after S7`).
- 2026-11-24: BUG-37 Implemented (`mac/bug-37-doctor-c5-gpu-queued`, claim `claims/item/BUG-37__mac-ag__20261124T220733857026Z__aaad783f.json`): reproduced/audited `v0.4.3` vs `v0.4.4` macOS releases (zero diff in `doctor.rs`/master/core; Scenario A/B1/B2 passed C5 `4–41 ms` at `ram_available_mb=2130`, exposing `sysinfo 0.30.13` subtracting `547,571` macOS compressor pages from `free + inactive + purgeable`, fixed on `master` by PR `#439` `sysinfo 0.38.4`); proved `doctor`'s `TaskRequirements::gpu` (`ram_mb: 1024`) stalls C5 in `is_seat_ram_short` whenever `512 <= ram_available_mb < 1024` while C3/C4 (`512`) and `submit --type gpu` (`0`) run; set `ram_mb = 0` on `doctor` probes in `crates/cli/src/doctor.rs` and added regression tests in `doctor.rs` (failing-first at `512`) and `scheduler.rs`.
- 2026-11-24: BUG-38 Implemented (pull request 453, branch `win/bug-38-usb-kit-windows`): fixed PowerShell `${InstallRoot}?` variable interpolation in `packaging/usb/uninstall.ps1:140` so interactive uninstall renders the full install path, and hardened `packaging/usb/install.ps1` `-Update` to collect and deduplicate stopped worker PIDs (`run\worker.pid` and `Win32_Process`), poll `Get-Process -Id` every `250 ms` up to `OXIDESWARM_USB_STOP_WAIT_MS` (default `15000 ms`) before removing `run\worker.pid`, and retry binary replacement (`Copy-Item`) every `250 ms` up to `OXIDESWARM_USB_COPY_WAIT_MS` (default `15000 ms`) on transient Windows sharing/user-mapped-section locks; added static and live Windows ConPTY + lock-retry regression tests (`test_windows_usb_bug38_static_prompt_and_update_wait` and `test_windows_usb_bug38_uninstall_prompt_and_update_retry_live`) in `tests/test_launcher_scripts.py` (with `tests/test_m1_challenger_hygiene.py` and the `test_windows_usb` suite passing on Windows 11).
- 2026-11-25: BUG-38 live-verified (`win/bug-38-live-check`, Drive `test_runs/win_bug38_live_2026-11-25.md`): installed `v0.4.4` (`e7aca4c7`) Kit A (`-Slots 1`, GPU `n`, throwaway loopback master) in ConPTY, verified `doctor` + `submit cmd /c ver`, then ran `origin/master` (`d88083f2`) Kit B `Update OxideSwarm.cmd` `3/3` times consecutively over the running worker (`Updated. Worker ... runs rusty-grid 0.4.4`, `0` lock errors, `doctor` passing after each), confirmed Kit B `Uninstall OxideSwarm.cmd` prints the full install path before `? [y/N]`, verified zero leftovers (process, folder, ACL grants, HKCU pointer), and removed throwaway master and kits.
- 2026-11-25: TEST-96 Partial (`win2/test-96-windows-loop`): verified `200/200` sequential passes on clean `origin/master` `d88083f22079c6878f273e6410493ba5138a68ac` on Windows 11 x86_64 (`10` physical / `12` logical cores, `16 GB` RAM, `rustc 1.96.0`, `CARGO_BUILD_JOBS=2`, `CARGO_INCREMENTAL=0`, isolated temp `HOME`/`TEMP`) under `1` Python `hashlib.sha256` CPU busy-loop child process (`wall` total `206.584 s`, min `0.770 s`, median `0.992 s`, max `2.808 s`; test `[timing]` `total` `25.819–292.559 ms`, median `45.050 ms`; `p3_multichunk_ack` `5.806–255.009 ms`, median `10.364 ms`; min free RAM `5.891 GiB`); stays `Partial | In` pending the `200/200` loaded Linux loop (`loop after S7`).
- 2026-11-25: TEST-93 Partial (`win/test-93-windows-loop`): verified `20/20` sequential loaded Windows passes on clean `origin/master` `d88083f2` (`cargo +1.96.0 test --locked -j 4 -p rusty_grid_master --test m2_challenger_1_stress -- --nocapture`) alongside `2` Python CPU busy loops (`x = (x * 1664525 + 1013904223) & 0xFFFFFFFF`): `12 passed; 0 failed` per run (`wall 1.891–3.922 s`, `median 3.312 s`, `total 64.125 s` after `107.687 s` `--no-run` prebuild; `[timing] QUIC 5MB saturation` `heartbeats=30`: `avg_latency 679.700 µs–1.65159 ms`, `max_latency 7.5054–16.1910 ms`); stays `Partial | In` pending `Do` step 3 (`20/20` runs under `6` Python CPU busy loops on macOS).
- 2026-11-25: TEST-96 Implemented (`win/test-96-linux-loop`, text moved to `docs/BACKLOG-ARCHIVE.md`): verified `200/200` sequential loaded Linux passes on clean `origin/master` `d88083f22079c6878f273e6410493ba5138a68ac` inside Docker `rust:1.96` (`rustc 1.96.1`, kernel `6.6.87.2-microsoft-standard-WSL2 x86_64`, `20` logical cores, `cargo test --locked -j 4 -p agent_mesh --lib client::tests::test_corrupt_and_multi_chunk_data_delivery -- --exact --nocapture`) alongside `1` `python3` `hashlib.sha256(4096B)` CPU busy loop (`wall` total `119.722 s`, min `0.440 s`, median `0.611 s`, max `0.788 s`; test `[timing]` `total 89.504–109.412 ms` median `93.208 ms`, `p3_multichunk_ack 42.672–47.266 ms` median `43.601 ms`; `agent-win-2` also verified `200/200` on Windows in PR #455); all `Do` and `Done when` steps are met.
- 2026-11-25: TEST-25 Partial (3-machine Stage C `S7` `lan-tcp` soak stopped at `17.81 h` / `17 h 48 m`, branch `mac/test-25-s7-3machine-record`): Mac M5 master + `win-case` + `win-dell` on PR `#395` `d8cf052e` (`win-dell` planned leave `21:30:33Z`, `win-case` stopped `01:38:43Z` on Antigravity host restart, not a product fault; `0`-worker tail `01:38:43Z`–`03:07:21Z` excluded); committed `benchmarks/endurance/results/2026-11-24-soak-17h48m-lan-tcp-macos-arm64-to-windows-amd64.json` (`49,355` unique results across `master-0..8.log` with `48,290` `0`, `1,065` `130`, `0` `124` timeouts, `0` duplicates, `0` `ERROR`/panics across master or `49` worker logs, `master-blobs` `<= 4 GiB` with `5,689` eviction events, `journal.bin` `1,123,749 -> 24 B`, `0` leftover processes); stays `Partial | In` pending a full `24 h` 3-machine run.
- 2026-11-25: TEST-99 added (Planned, In; claim `claims/item/TEST-99__win__20261125T031742011362Z__df7e9ebe.json`, `win2/test-99-master-members-tempdir-acl`): `8` `rusty_grid_master` `members`/`registry` unit tests fail deterministically (`428 passed; 8 failed`) in both plain developer env and isolated `E-D2` harness on Windows 11 (`d88083f2`) because they pass `tempfile::tempdir().path()` directly to `MemberStore::load_from_dir` when `%TEMP%` has foreign ACEs instead of a private subdirectory created via `create_private_dir_all`.
- 2026-11-25: BUG-39 added (Planned, In; claim `claims/item/BUG-39__win__20261125T031711167999Z__aa5175b1.json`, `win2/bug-39-icacls-unresolvable-sid`): `private_file::windows_tests::icacls_printed_remedies_remove_both_inherited_and_explicit_foreign_grants` (`crates/core/src/private_file.rs:2135`) fails deterministically in both plain developer env and isolated `E-D2` harness (`50/50`) on Windows 11 (`d88083f2`) because `icacls /remove:g "*<sid>"` exits `1332` (`ERROR_NONE_MAPPED`) when the DACL carries an unresolvable SID.
- 2026-11-25: TEST-99 Implemented (`win2/test-99-fix-master-members-tempdir`, pull request `462`): updated all 8 `rusty_grid_master` `members`/`registry`/`server::auth_and_member_tests` unit tests across `crates/master/src/members.rs` (`5`), `crates/master/src/registry.rs` (`1`), and `crates/master/src/server/auth_and_member_tests.rs` (`2`) to place their `MemberStore` inside `dir.path().join("members")` (created privately via `create_private_dir_all` on first persist) rather than raw `tempfile::tempdir().path()` while keeping open-directory refusal tests unchanged (`0` product code changes); verified before-fix failures (`25/30`, `0/1`, `6/8`) and after-fix passes (`30/30`, `1/1`, `8/8` on plain Windows `%TEMP%`; `436/436` `--lib` under foreign-`RX` local `TEMP`; `fmt`, `-j 2` `clippy` `0` warnings, `test_m1_challenger_hygiene.py` `5/5`, and `f2_t2_backlog_no_duplicate_ids_and_valid_lines` `1/1`).
- 2026-11-25: BUG-39 Implemented (`win/bug-39-icacls-remedy`, pull request `461`): added `ACE_FLAG_INHERITED` (`0x10`), `explicit_offending_sids`, `sid_is_resolvable` (`LookupAccountSidW`), and `*_for_aces` / `*_with_resolver` builders across `crates/core/src/private_file.rs`, `crates/worker/src/sandbox.rs`, and `crates/master/src/members.rs` so inherited-only ACEs are omitted from `/remove:g` (stripped by `/inheritance:r`) and explicit unresolvable SIDs emit `icacls "<path>" /reset && icacls "<path>" /inheritance:r /grant:r ...` (`exit 0`); updated `packaging/usb/install.ps1` (`Test-SidResolvable` + `Get-SandboxBaseFix` emitting `icacls "<dir>" /reset` on non-root dirs with unresolvable explicit SIDs, `$null` on drive roots); added failing-first Windows test (`icacls_printed_remedy_handles_inherited_and_explicit_unresolvable_sids`), 3 pure cross-platform builder unit tests, and `test_windows_usb_bug39_sandbox_base_fix_unresolvable_sid` (`tests/test_launcher_scripts.py`), with `rusty_grid_core --lib` (`313/313`), `sandbox::tests` (`18/18` isolated temp), `members` (`30/30` isolated temp), `StaticRepositoryChecks`, `test_m1_challenger_hygiene.py` (`5/5`), `fmt`, and workspace `clippy` (`0` warnings) passing.
- 2026-11-25: Release 0.4.5 prepared (no wire change: protocol 10, store format 4): the Windows USB kit update (BUG-38),
  the macOS RAM reading and `doctor` probes (BUG-37), BUG-33 to BUG-35, BUG-39, TEST-88, ADOPT-3, AX-1, AX-2, FEAT-5,
  MESH-2, MESH-3, 3D-2, 3D-3, TEST-24 to TEST-26 and test fixes up to TEST-99; approved by the owner in chat.
- 2026-11-26: BUG-41 Implemented (`mac/bug-41-doctor-c8-relay-warn`): added `THROUGHPUT_PROBE_RELAY_BYTES` (`1 MiB`), `throughput_probe_bytes_for_worker`, `format_throughput_mbps` (`{:.2}` below `1.0 MB/s`), and `judge_throughput` in `crates/cli/src/doctor.rs` (plus `docs/design/0001-two-node-readiness.md` and `docs/reference.md`) so relayed workers fetch `1 MiB` and report `WARN` with their measured rate instead of timing out at `60 s` on `8 MiB`, while timeouts/refusals/failures stay `FAIL` and direct/TCP probes stay `8 MiB` `PASS`; verified failing-first resolved: `test_bug41_relayed_worker_c8_uses_smaller_probe_and_warns_with_rate` -> `doctor::tests` (`11/11`), `cli_doctor_e2e` (`7/7`), `f2_t2_backlog_no_duplicate_ids_and_valid_lines` (`1/1`), `test_m1_challenger_hygiene.py` (`5/5`), `fmt`, workspace `clippy` (`0` warnings), and `ox-mode test size`.
- 2026-11-26: BUG-40 Implemented (`win/bug-40-ticket-only-no-tcp-fallback`): `resolve_worker_target_from` (`crates/cli/src/cli_app/worker.rs`) now resolves `master_addr` to `""` when a P2P ticket is set without an explicit `--master` / `RUSTY_GRID_MASTER[_ADDR]` / `[worker].master` (keeping explicit master+ticket fallback and Android unchanged, and passing `iroh://<node_id>` to `announce_peer_secret`); `WorkerClient::establish_stream` and `establish_p2p_with_ticket` (`crates/worker/src/client/session.rs`) now log `master=iroh://<node_id>` on P2P attempts, stale errors, ticket-only failure warnings, and explicit TCP fallback warnings (`tcp_fallback=<addr>`); updated `docs/reference.md`. Verified failing-first tests before fix and post-fix Windows 11 passes (`rusty_grid_cli --lib` `231/231`, `rusty_grid_worker --lib client::tests` `85/85`, `worker_connection_lifecycle` `12/12`, `rusty_grid_android_bridge --lib` `16/16`, workspace `clippy` `0` warnings, `fmt`, live `oxideswarm.exe` smoke check, `test_m1_challenger_hygiene.py`, `f2_t2_backlog_no_duplicate_ids_and_valid_lines`).
- 2026-11-26: TEST-95 Implemented (`mac/test-95-loaded-loop`): verified `20/20` sequential loaded runs of `python3 -B -m unittest tests/test_wave3_e2e.py -v` on clean `origin/master` `fc95e4c9` (`macOS arm64`, `nice -n 10`, `4` Python CPU busy loops, private per-run `HOME`/`OXIDESWARM_HOME`/`TMPDIR`, `OXIDESWARM_PROFILE=debug`, `OXIDESWARM_E2E_TIER=all`): `65/65` tests passed per run (including both `--fail-fast` tests `test_t2_ax2_03_fail_fast_cancels_slow_remaining_shards` and `test_t3_03_build_once_with_fail_fast_cancels_remaining_shards`), `0` failures (`min 113.933 s`, `median 119.161 s`, `max 126.237 s`, `total 2,398.919 s`).
- 2026-11-26: TEST-93 Implemented and TEST-86 updated (`mac/test-93-macos-loaded-loop`): verified `20/20` sequential loaded macOS runs of `cargo test --locked -j 4 -p rusty_grid_master --test m2_challenger_1_stress -- --nocapture` on clean `origin/master` `b253f601` (`nice -n 10`, `6` Python CPU busy loops, isolated per-run `HOME`/`OXIDESWARM_HOME`/`TMPDIR`): `12 passed; 0 failed` per run (`min 0.516 s`, `median 0.569 s`, `max 1.184 s`, `total 12.042 s`; `[timing] QUIC 5MB saturation` `avg_latency 498.505 µs–750.279 µs`, `max_latency 2.4885 ms–7.825583 ms`); updated `TEST-86` (`Partial | In`) with `33/33` passing `workspace tests (macos-latest)` jobs across all `master` push CI runs since `2026-11-24T00:00:00Z` (`45297098266` through `45781445276`, `0` `test_ax2_shard`/`test_ax1_matrix` stalls).
- 2026-11-26: TEST-101 Implemented (`win2/test-101-default-path-oxideswarm-home`, claim `claims/item/TEST-101__win__20261126T080448414890Z__9d72ebc8.json`): refactored `ClusterSecret::default_path()` in `crates/core/src/cluster_auth.rs` to delegate to private `default_path_with(env)` without changing product behaviour or calling `std::env::set_var`, updated `default_path_lives_under_home` to test the `HOME`/`USERPROFILE` branch deterministically, and added `default_path_honours_oxideswarm_home_override`; verified `20/20` with `OXIDESWARM_HOME` set and `20/20` without `OXIDESWARM_HOME` on Windows.
- 2026-11-26: TEST-100 added and Implemented (`mac/test-100-endurance-soak-leftover-pids`, claim `claims/item/TEST-100__mac-ag__20261126T075303895610Z__d9eab88c.json`): added failing-first `test_endurance_no_duplicate_top_level_defs_and_soak_cluster_contract` in `tests/test_endurance_harness.py` (failed before fix on the 5 duplicate top-level definitions from `751be5b5` and detached `SoakCluster.leftover_pids`), removed the identical duplicate `resolve_master_arg..RemoteEnduranceCluster` block (`lines 3705-3978`) in `benchmarks/endurance/endurance.py` so `leftover_pids` returns to `SoakCluster`, and verified `tests/test_endurance_harness.py` (`40` tests: `39` ok, `1` skipped), `tests/test_m1_challenger_hygiene.py`, `fmt`, workspace `clippy`, and a 5-minute loopback soak (`--duration 5m --fault-scale 0.1 --sample-interval 5s`, `6/6 PASS`, `280/280` tasks, `leftover_pids=[]`).
- 2026-11-26: TEST-102 Implemented and TEST-90 Implemented (`mac/test-102-soak-probe-p99`, claim `claims/item/TEST-102__mac-ag__20261126T181703649531Z__14209a41.json`): CI run `45821686282` (`034f5725`, `ubuntu-latest` `endurance (loopback)`) passed `transfer` (`6/6`), `1_accounting` (`2,185/2,185`), `2_resource_plateau`, `3_disk_and_journal` (Linux `--workspaces` `0700` confirmed, closing `TEST-90`), `5_clean_stop`, and `6_fault_injection` (`16/16`), failing only `4_probe_p99` (`67.402 -> 330.897 ms`, `ratio 4.9093` on `14`/`16` probes despite lower late median `31.28 vs 32.38 ms`) due to 60 s probe cadence, missing latency floor, and 15 s fault pad; added `--probe-interval 6s` (`min(6s, --sample-interval)`), `30` clean probes/window minimum, `100 ms` floor (`max(1.5x baseline, 100 ms)`, catching `30 -> 200 ms` uniform regressions), `30 s` post-fault exclusion pad (`soak_fault_pad_seconds`), failing-first tests in `tests/test_endurance_harness.py`, and design `0065` status-log update.
- 2026-11-28: Release 0.4.6 prepared (no wire change: protocol 10, store format 4): the stability release of Phase 12 (exit check of Q80 as revised by Q103), with BUG-40, BUG-41, TEST-86, TEST-90, TEST-93, TEST-95, TEST-100 to TEST-102, the TEST-25 remote-worker soak mode and LV-14; approved by the owner in chat.
- 2026-11-27: HOST-1 to HOST-5 added (Planned, Out) from [design 0114](design/0114-llm-worker-host.md), pull request 495; the owner decided Q104 to Q107 at the recommended defaults (no OxideSwarm OS, no own engine, measure first, normal priority only in the headless image).
- 2026-11-27: TEST-86 Implemented under the Q103 rule (`51/51` green `workspace tests (macos-latest)` jobs on `master` since 2026-11-24). TEST-26 Implemented under the Q103 rule (green on `master` runs `45889278688` and `45946160149`). TEST-103 added (Planned, In): the started run `45975322901` failed only `4_probe_p99` on two isolated `~400 ms` probes while the median stayed at `27-28 ms`; the owner decided in chat that 0.4.6 is tagged with this recorded as a false failure of the check.
- 2026-11-27: TEST-104 added (Planned, In): the started run `46014247326` failed only `workspace tests (windows-latest)`, one Windows isolation test whose PowerShell task printed nothing within the capped `35 s`; first failure of that job in `52` `master` runs since 2026-11-24. The owner decided in chat to tag 0.4.6 with TEST-104 recorded as well.
- 2026-11-28: TEST-103 Partial (`mac/test-103-soak-probe-robustness`): replayed CI run `45975322901` (`439` probes, `base_p99=135.246 -> late_p99=302.410 ms`, `p95=96.762 ms` with only `3.24 ms` below `100 ms`), switched `check_soak_probe_p99` pass/fail metric in `benchmarks/endurance/endurance.py` to `p90` (`32.592 -> 34.270 ms <= 100 ms` on `45975322901`; `71.949 ms <= 100 ms` on `45821686282`; uniform `110`/`200 ms` shifts still fail) while retaining `p95`/`p99` diagnostics and adding a `5 s` pre-fault pad (`soak_pre_fault_pad_seconds`), updated design `0065` D3 #6.4 and `benchmarks/endurance/README.md`, and verified `tests/test_endurance_harness.py`. Stays `Partial` awaiting two green `endurance (loopback)` runs on `master`.
- 2026-11-29: TEST-103 review follow-up (`mac/test-103-soak-probe-robustness`, pull request 500): `check_soak_probe_p99` keeps the `p90` ratio check and adds the absolute bound `late_p99 <= 1000 ms` (`SOAK_PROBE_P99_CEILING_MS`, `p99_ceiling_ok`, reason `late_p99_above_ceiling`) plus the diagnostic `slow_fraction`, so a regression that slows up to 10% of probes by seconds still fails; the replays of runs `45975322901` and `45821686282` still pass.
- 2026-11-28: TEST-25 Partial (`mac/test-25-24h-record-2026-11-27`): committed raw `24 h` monotonic / `19.5 h` active-worker 3-machine LAN TCP soak record `benchmarks/endurance/results/2026-11-27-soak-24h-lan-tcp-macos-arm64-to-windows-amd64.json` (`07caa5ae` `0.4.5` release, `86,658.8 s`, `all_passed: false`; failures only partly explained (probe failures from `71,776 s`, before the sleep; last `~4.5 h` without a live worker and last `~2 h` without a master; ledger has no per-task time or error text): `win-dell` `14:58:01Z` Antigravity restart, `win-case` `01:45:30Z` owner leave, Mac sleep (run started on battery, a breach of the D4.3 / Q57 precondition) + changed DHCP address, `master-11` `os error 49`; `63,420/63,420` submitted/completed, `0` lost, `0` duplicates, `0` queue errors, `1` `reused_input` `actual: null` hash mismatch `01f7e5e7-cb28-4c31-9803-a932f537dc30`; `0` fault errors pre-`win-dell` & `0` Mac/`win-case` fault errors pre-`win-case`; Mac master RSS `10.1–170.1 MiB`, `blob_store_ok: true` `<= 4 GiB`, `11` compactions `-> 24 B`, active-worker probe median `100.96–104.46 ms`, `leftover_pids: []`). Stays `Partial | Out` pending a rerun on mains power with both workers alive throughout, and investigation of `01f7e5e7-cb28-4c31-9803-a932f537dc30`.
- 2026-11-29: BUG-36 Implemented (pull request 486, open, branch `win2/bug-36-whole-run-wait-budget`): `--wait-secs` / MCP `wait_secs` is the whole-run client wait budget of `submit --matrix`, `shard` and `submit --wait` (default `max(1, tasks) * max(1, timeout_secs) + 5` s), `--timeout-secs` is only the per-task worker timeout, `DEFAULT_SHARD_TIMEOUT_SECS` rose from `60` to `300`, and MCP `shard` `wait_secs` is no longer an alias of `timeout_secs`; no wire change.
- 2026-12-01: BUG-43 Implemented (`win/bug-43-windows-startup-cpu-false-hold`, claim `claims/item/BUG-43__win__20261201T170637584395Z__29d65fba.json`, text in `docs/BACKLOG-ARCHIVE.md`): reproduced `7/9` live Windows 11 starts (`306bdac3` and merged `origin/master` `0c055780`) booting directly into `state=held ("host cpu above limit")` (`74.5–100.0%` reported on idle `10–23%` host) because `WorkerTreeCpuSampler::sample_external_cpu_pct` (`crates/worker/src/limits.rs`) polled `sysinfo` `< 1 ms` after `WorkerTreeCpuSampler::new()` (below `sysinfo::MINIMUM_CPU_UPDATE_INTERVAL = 200 ms`) and `sync_and_evaluate_limits` (`crates/worker/src/client/session.rs`) copied `cached_limit_probes.host_cpu_pct` without `.take()`. Tracked `last_cpu_refresh: Instant` in `WorkerTreeCpuSampler` (returning `None` before `MINIMUM_CPU_UPDATE_INTERVAL`) and consumed `cached_limit_probes.host_cpu_pct` via `.take()`; verified two failing-first unit tests (`tree_cpu_sampler_skips_startup_sample_before_minimum_cpu_update_interval` and `sync_and_evaluate_limits_consumes_cached_cpu_sample_once`), `limits::tests` (`18/18`), `net9b_contributor_limits` (`7/7`), `net9a_contributor_controls` (`2/2`), workspace `clippy --all-targets -- -D warnings`, `fmt`, and `10/10` consecutive live Windows 11 worker starts (`--local-max-cpu-pct 45`, `0` false holds).
- 2026-12-01: TEST-105 Implemented (`win/test-105-opaque-suite-flakes`, claim `claims/item/TEST-105__win__20261201T153155133452Z__e47c18ae.json`, text in `docs/BACKLOG-ARCHIVE.md`): reproduced all 8 Windows parallel-load flakes in `crates/cli/tests/e2e_opaque_suite.rs` (`0/5` passing on `origin/master` `0eea9324` under 4 CPU busy loops: `f6_t1_workers_json_shows_speed_tag`, `f6_t1_dashboard_exposes_worker_speed`, `t3_f4_f6_dashboard_and_cli_speed_surface_consistency`, `f6_t1_speed_aware_batch_steering_m1`, `s3_heterogeneous_speed_and_repeatable_straggler_pipeline_e2e`, `f5_t2_repeatable_under_10s_never_duplicated`, `f5_t1_repeatable_sibling_failure_tolerated`, `f5_t2_repeatable_10pct_cluster_slot_copy_cap`). Warmed shells with worker-unique `TaskKey`s (`warm_sh`), replaced `$(cat mode.txt)` subshell forks with POSIX builtin `read -r d < mode.txt` (`SPEED_SH`), scaled `w-slow`'s synthetic sleep from `w-fast`'s observed `SpeedBook` EMA (`prime_sh_ema` / `prime_pair_scaled`), replaced racy `block_fast(..., 2|3)` / `sleep 12` blockers with `sub_while_fast_blocked` (block `sleep 60`, `wait_run` on target, cancel blocker), synchronized `f5_t1_repeatable_sibling_failure_tolerated` via marker files (`SPEC_STARTED` / `SLOW_DONE`) with a fast `$HOME/primed` gate, and gave straggler waiters `STRAG_TO` (`90 s`) plus command args on timeout; verified `10/10` consecutive parallel runs of all 8 targets + 3 siblings (`110/110`, wall `18.88–27.31 s`, median `19.87 s`) under 4 CPU busy loops plus full `e2e_opaque_suite` (`95/95`).
- 2026-12-02: Release 0.4.7 prepared (no wire change: protocol 10, store format 4): Windows USB kit developer toolset (TOOL-1, TOOL-3 to TOOL-5; pull requests 477 and 479), contributor controls (NET-9a #478, NET-9b #481, guide/reference #523), whole-run --wait-secs budget (BUG-36 #486), worker control socket and startup CPU fixes (BUG-42 #524, BUG-43 #522), dependency updates (tokio-tungstenite 0.29 #503, curve25519-dalek 5.1.0 / RUSTSEC-2026-0620 #517, snow 0.10.2 / RUSTSEC-2026-0626 #521), TEST-25 3-machine soak record (#499), TEST-103 (#500), and TEST-105 (#525).
- 2026-12-01: TEST-104 Partial (`win/test-104-windows-isolation-timeout`): reproduced `0` hangs across `200/200` Windows 11 runs (`RUSTY_GRID_REQUIRE_APPCONTAINER=1`: `50` alone + `50` under `4` busy loops on clean `abe9f283`, and `50` alone + `50` under `4` busy loops on `2832f943`), while observing real PowerShell startup spikes up to `5696 ms` (`fs+net`, `38×` median `148 ms`) and `1926 ms` (`off`, `17×` median `113 ms`) even on an idle desktop; removed the silent `60 -> 35 s` timeout clamp in `win_task`/`win_cmd_task` (`crates/worker/tests/test_feat3_os_isolation.rs`) and added `[timing]` prints for `to_task_started` and `total` ms without asserting a wall-clock window. Stays `Partial | In` pending `20` green `workspace tests (windows-latest)` jobs on `master`.
- 2026-12-02: TEST-106 Implemented (`win/test-106-soak-probe-wait-secs`, claim `claims/item/TEST-106__win__20261202T105638976353Z__943b7fb2.json`, text in `docs/BACKLOG-ARCHIVE.md`): 4 h Windows loopback soak on `f1ecfb11` completed all `13,080/13,080` master tasks with `0` lost/duplicates/errors, failing `1_accounting` strictly on 2 probes (`t = 3600.84 s`, `65,025.4 ms`; `t = 10804.24 s`, `65,019.1 ms`) that hit `BUG-36`'s `65 s` default `--wait-secs` while queued behind the simultaneous `worker_kill` (`60 s`) + `link_cut` (`30 s`) + `queue_burst` (`80` tasks) triple fault. Added `SOAK_PROBE_WAIT_SECS = 240` (`--wait-secs 240`, subprocess `timeout=270.0`), `SOAK_OUTPUT_WAIT_SECS = 660` (`--wait-secs 660`, subprocess `timeout=690.0`), and `T8` subprocess `timeout=150.0` in `benchmarks/endurance/endurance.py`, plus failing-first `test_soak_probe_and_output_explicit_wait_secs_test106` in `tests/test_endurance_harness.py`.
- 2026-12-02: LV-14 step 3 post-merge verification (`origin/master`): confirmed `GOVERNANCE.md`, `CODE_OF_CONDUCT.md`, `LICENSE-MIT`, and `LICENSE-APACHE` are present on `master` (with root `LICENSE` removed and linked from `README.md`, `CONTRIBUTING.md`, and `docs/README.md`) and `gh api repos/DuongNAD/OxideSwarm --jq .license` returns `spdx_id: "Apache-2.0"` (no longer `NOASSERTION`); step 4 (`.github/FUNDING.yml`) remains owner-gated.
- 2026-12-03: TEAM-1 (#475), TEAM-2 (#480), and TEAM-3 (#482) Implemented ([design 0111](design/0111-team-plan-leases-and-verify-gate.md): shared `.oxideswarm/plan.toml` + `plan check`/`status` + MCP `plan_snapshot`, git ref task leases + worktrees + `plan check-diff` + MCP `task_claim`/`task_renew`/`task_release`, and fail-closed `oxideswarm verify` gate + MCP `verify`). Index recount: 319 items, 220 Implemented, 20 Partial and 79 Planned; 15 open items are In and 84 are Out.
- 2026-12-03: TEAM-4 Implemented (`mac/team-4-circuit-breaker`, pull request 484, [design 0111](design/0111-team-plan-leases-and-verify-gate.md)): added lease circuit breaker (trip after 3 consecutive identical verify failures + person notice), `oxideswarm plan unblock`, per-agent hourly verify cap (`--max-verifies-per-hour` / `OXIDESWARM_MAX_VERIFIES_PER_HOUR`), MCP `verify` `remote`/`agent` parameters, and `.oxideswarm/verify` workspace scan exclusion. Index recount: 319 items, 221 Implemented, 20 Partial and 78 Planned; 15 open items are In and 83 are Out.
- 2026-12-03: TEAM-5 Implemented (`win2/team-5-pr-body-generator` #483 and `win2/team-d7-first-wave-plan` #485, [design 0111](design/0111-team-plan-leases-and-verify-gate.md) D6/D7): added `oxideswarm plan pr-body` / `plan done` and committed `.oxideswarm/plan.toml` with CI verify profiles (`ci-linux`, `ci-macos`, `ci-windows`) and first-wave task graph (`TEAM-1`–`TEAM-5` `done`, `BUG-45`/`LINK-1`/`REL-048` `open`). Index recount: 319 items, 222 Implemented, 20 Partial and 77 Planned; 15 open items are In and 82 are Out.
- 2026-12-05: Status sync on `origin/master` `f7bbf215` (`win2/docs-batch-2026-12-05`): recorded merged `TRAY-1`/`TRAY-4` macOS menu-bar & `launchd` (#535), `LINK-1` `oxideswarm mcp --relay-url` (#548), `ADOPT-4` workload guides (#555 Blender GPU, #558 ffmpeg, #561 pytest/unittest, #567 CMake/CTest, #572 Pillow, #574 TEAM-1..5), Phase 6 readiness notes (#562 APP-1/R22, #576 LLM-14), D5/E4 doc syncs (#559, #563–#565, #568–#571, #573, #575, #577–#583), and D6 `ox-mode` exit-code clamp (#586); added `BUG-49` (Windows 11 H4 tray field-test fixes: fullscreen toggle resume, `--status --json` guard flag, Limits preset checkmarks), `BUG-50` (Windows USB installer `-Encoding ASCII` and `revoke-isolation-acls.ps1` PS 5.1 ANSI corruption on non-ASCII profile paths), and `BUG-51` (Windows tray supervisor child orphaning on abnormal exit without `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object + swallowed backend thread panics, PR #587 open) as `Planned | In`. Index recount: 330 items, 231 Implemented, 24 Partial and 75 Planned; 22 open items are In and 77 are Out.
- 2026-12-05: TEST-25 full `24 h` (`86,407.5 s`) Windows 11 loopback soak record (`win/docs-batch-2026-12-05`): committed `benchmarks/endurance/results/2026-12-05-soak-24h-loopback-windows-amd64-intel-core-i5-14600kf.json` on `master` `688ecfeb` (`release --features gpu-wgpu`, 3 workers incl. RTX 5060 Ti `worker0`, `all_passed: true`, `6/6` D3 checks PASS: `78,813/78,813` tasks, `0` lost/duplicates/errors, `13,613/13,613` probes ok with clean hour-2 vs hour-24 `p90` `207.11 -> 283.92 ms` [ratio `1.3709`], `12/12` compactions to `24 B`, `152/152` faults ok, `0` leftovers) and updated `benchmarks/endurance/README.md`, `docs/design/0065-large-transfer-and-long-run-tests.md`, and `docs/BACKLOG.md`; `TEST-25` stays `Partial | Out` pending an uninterrupted `24 h` 3-machine LAN TCP rerun (Q57). Index recount: 330 items, 231 Implemented, 24 Partial and 75 Planned; 22 open items are In and 77 are Out.
- 2026-12-06: Release 0.4.8 prepared (no wire change: protocol 10, store format 4, synced to `origin/master` `dfaf88de`, merged in `#536` at `93664f53` and pinned on `release/0.4.8-q108`): shared team plan, leases, and verify gate (`TEAM-1` to `TEAM-5` #475/#480/#482/#483/#484/#485), native Cargo `--build-once` (`AX-2` #584), usable VRAM (`FEAT-9b` #512/#514), Windows and macOS contributor tray apps (`TRAY-1`/`TRAY-4` #494, `TRAY-2` #535, `BUG-51` #587), Windows USB external-bus check (`USB-1` #541), MCP custom relay (`LINK-1` #548), proactive hold status (`BUG-44` #526), verify record persistence (`BUG-46` #553), PowerShell 5.1 USB foreign-rights fix (`BUG-48` #585), `CI-2` (#540), `D6` & E5 safety/reliability hardening (#528/#529/#531/#533/#534/#538/#539/#543/#586/#589/#593/#595/#597–#610), `TEST-104`/`TEST-106`/`TEST-108` + `TEST-25` 24 h Windows soak record (#611), dependency updates (#507–#510), and `ADOPT-4`/`D5`/`H3`/`LV-5`/`LV-14`/`LV-15`/`R21`/Phase 6 docs (#588, #590 et al.).
- 2026-12-06: Status sync on `origin/master` `9cf17e34` (`win2/docs-batch-2026-12-06`, V3/V4): marked `AX-2` **Implemented** (#584 native Cargo `--build-once` workspace build & shard distribution + #590 `docs/guides/rust-workspace-build-once.md` live macOS M5 record alongside the 2026-11-24 3-worker R2/M1 record), added `BUG-48` **Implemented** (#585 PowerShell 5.1 `Get-ForeignRights` array return), marked `BUG-51` **Implemented** (#587 Windows tray kill-on-close Job Object & backend panic surfacing), marked `APP-1` **Partial | Out** (#590 two-machine P2P coding-agent + RTX model server trial; LIVA follow-up remains under Q98), marked `TRAY-3` **Partial | In** (#535 macOS `launchd` logon agent management, while USB kit/installer tray registration & `--no-tray` remain; first-run join `TRAY-2` is open in #594 `[C]`), linked #588/#590 under `ADOPT-4`, #592 (open) under `BUG-49`, and #611 under `TEST-25`, and noted E5 reliability hardening PRs (#589, #593, #595, #597–#610) merged on `master`. Index recount: 331 items, 234 Implemented, 25 Partial and 72 Planned; 20 open items are In and 77 are Out.
- 2026-12-06: `UPD-1` added as `Partial | In` (`mac/upd-1a-remote-update-core`, [design 0118](design/0118-remote-update.md)): added `oxideswarm update` (`--check`, `--version`, `--yes`, `--rollback`, `--no-restart`, `--json`), strict host-allowlisted HTTPS/loopback client, signature-first ed25519 + SHA-256 verification (fail-closed placeholder key until owner key custody `Q109`/`Q111`), pure safe-Rust `.tar.gz`/`.zip` extraction with pre-swap `--version` smoke check, macOS/Linux atomic swap/rollback (`apply_unix.rs`), Windows `apply_windows.rs` contract hook for `UPD-1b`, and shared loopback `FakeReleaseServer` (`update::test_server`) with offline E2E tests (`tests/update_e2e.rs`). Index recount: 332 items, 234 Implemented, 26 Partial and 72 Planned; 21 open items are In and 77 are Out.
- 2026-12-07: Added `PWR-1` to `PWR-4` (`Planned | In`, [design 0121](design/0121-worker-sleep-resilience.md), `Q115` decided by the owner on 2026-12-07, `mac/pwr-design-0121` PR `#627`): sleep simulation harness (`PWR-1`, PR `#635` open), wall-clock vs monotonic wake detection (`PWR-2`), OS pre-sleep `Disconnecting` notices (`PWR-3`, zero wire change), and keep-awake-while-working (`PWR-4`: on only while a task runs on mains power, off on battery, never blocks lid-close/user sleep, tray toggle default on). Index recount: 336 items, 234 Implemented, 26 Partial and 76 Planned; 25 open items are In and 77 are Out.
- 2026-12-07: Status sync on `origin/master` `7310e90c` (`agent-win-2/docs-batch-2026-12-07`, V4): marked `PWR-1` **Implemented** (#635 cross-platform sleep simulation harness), marked `PWR-2` **Implemented** (#636 wall-clock vs monotonic wake detection), moved `TRAY-2` to **Partial | In** (#594 first-run join from token/invite/USB kit merged; tray verified-updates UI remains), linked `#622` (`UPD-1c`), `#623` (`UPD-1a`), and `#624` (`UPD-1b`) under `UPD-1` (stays `Partial | In` pending `release.yml` signing & owner ed25519 key custody `Q109`/`Q110`), linked `#637` (open) under `PWR-3`, added `BUG-47` (#591), `BUG-52` (#629), `BUG-53` (#628), and `TEST-110` (#633) as **Implemented**, recorded `0.4.8` Q108 3/3 green in `docs/ROADMAP.md`, and added the draft `TRIAL-1` one-week friend trial guide (`docs/guides/friend-trial-049.md`). Index recount: 341 items, 241 Implemented, 27 Partial and 73 Planned; 23 open items are In and 77 are Out.
- 2026-12-07: `BUG-50` Implemented (`win/bug-50-ps1-unicode-encoding`): replaced `-Encoding ASCII` with UTF-8 without BOM (`Write-Utf8NoBomLines` / `Append-Utf8NoBomLine` / `Read-Utf8Lines`), UTF-16LE (`-Encoding Unicode`) for the WSH `.vbs` launcher, and `Push-Location` for `tar.exe` in `packaging/usb/install.ps1`, and switched `windows/revoke-isolation-acls.ps1` to explicit UTF-8 `ReadAllLines`, plus live PowerShell 5.1 regression tests (`Bug50WindowsPs1UnicodeEncodingTest` in `tests/test_launcher_scripts.py`). Index recount: 342 items, 242 Implemented, 27 Partial and 73 Planned; 23 open items are In and 77 are Out.
- 2026-12-07: Added `TEST-112` (`Planned | In`, `claims/item/TEST-112__win__20261207T132701434699Z__924c737e.json`): rare `runs=2` race in `tests/master_restart_recovery.rs:1165` (`rv158_probe_result_during_master_shutdown_is_lost_and_task_reruns`) observed in CI run `47822294993` attempt 1 (`workspace tests (ubuntu-latest)` `146639701392`, unrelated to `#386`) with full log excerpt preserved in the item. Index recount: 343 items, 242 Implemented, 27 Partial and 74 Planned; 24 open items are In and 77 are Out.
- 2026-12-08: Release 0.4.9 prepared (protocol 11: `PROTOCOL_VERSION_CURRENT = 11`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 10`, store format 5 — `STORE_FORMAT_VERSION = 5`, reads `1..=4`, rollback to `<= 0.4.8` needs pre-upgrade `--state-dir` backup — master-first rolling upgrade from `0.4.8`, synced to `origin/master` `08b948ea`, 52 merged PRs since `v0.4.8`): protocol 11 train & `BUG-22` cancelled-task reporting (`#386`), revoked-member submitted task cancellation (`ENROLL-1c` step 2 `#596`), verified remote update CLI/Windows/USB kit (`UPD-1a` `#623`, `UPD-1b` `#624`, `UPD-1c` `#622`), cross-platform worker sleep resilience and Windows keep-awake (`PWR-1` `#635`, `PWR-2` `#636`, `PWR-3` Windows `#637` and macOS/Linux `#644`, `PWR-4` Windows `#645`), contributor tray first-run join (`TRAY-2`/`TRAY-3` `#594`), tiered macOS PR CI (`CI-3` `#647`), `BUG-45` (`#544`), `BUG-47` (`#591`), `BUG-49` (`#592`), `BUG-50` (`#649`), `BUG-52` (`#629`), `BUG-53` (`#628`), `BUG-54` (`#663`), `D6` (`#530`), `serde_json` security update (`RUSTSEC-2026-0649`/`0650` `#646`), `TEST-110` (`#633`), `TEST-111` (`#655`), `TEST-112` (`#659`) + security mutation, Windows isolation, CLI, and master error-path coverage suites (`#617`/`#619`/`#621`/`#625`/`#630`–`#632`/`#634`/`#639`/`#640`/`#643`/`#654`/`#656`–`#658`/`#660`/`#662`/`#664`/`#665`), and `TRIAL-1`/`FLAG-1`/`N12`/design/benchmark docs (`#614`/`#626`/`#627`/`#638`/`#641`/`#642`/`#652`/`#653`/`#661`).
- 2026-12-12: Q116 to Q120 decided by the owner: TRAY-1 to TRAY-4 and UPD-1 moved Out of the finish line of design 0088; BUG-22 (#386), CI-3 (#647), BUG-49 (#592), PWR-3 (#637, #644) and TEST-112 (#659) recorded Implemented, shipped in `0.4.9`; PWR-4 Implemented (Windows #645 in `0.4.9`, macOS and Linux #650 after it); AX-3 split into AX-3a and AX-3b (Q118).
- 2026-12-13: E2/E3 bookkeeping sync (`agent-win-2/docs-batch-2026-12-13`, WB4): marked `TEST-103` (`#500`) Implemented per `agent-mac-ag` `MA5` (`8/8` CI `endurance (loopback)` runs green since `#500` including `master` `46850214279` and `47834122793`, plus `20/20` local `tests/test_endurance_harness.py` PASS); added Index rows for `TEST-111` (`#655`), `TEST-113` (`#645`), `TEST-114` (`#669`), `TEST-115` (`#682`), `TEST-117` (`#674`), and `BUG-54` (`#663`) as Implemented, `TEST-116` (`#670` diagnostics) as `Partial | In`, and `TEST-118`, `TEST-119` (newly claimed from 2026-12-08 `master` push CI audit of run `48093692064`), `BUG-55`, `BUG-56` (`#685` open), and `BUG-57` (`#686` open) as `Planned | In`; linked `#649` on `BUG-50`. Index recount: 355 items, 255 Implemented, 27 Partial and 73 Planned; 18 open items are In and 82 are Out.
- 2026-12-13: WB14/WB18/WB24 (`MA16`) backlog & roadmap sync (`agent-win-2/docs-batch-2026-12-13`, Docs Batch 2): backfilled verified merged PR numbers on 23 Implemented/Partial rows; marked `TEST-104` (`#513`), `TEST-119` (`#695`), `BUG-57` (`#686`), and `BUG-58` (`#689`) Implemented; updated `AX-3` to `Partial | In` (`#440` design `0109`, `AX-3a` `#691` merged, `AX-3b` `#516` draft); linked `CACHE-1` (`#412` draft), `BUG-55` (`#694`), `BUG-60` (`#696`), `BUG-61` (`#697`), `TEST-118` (`#690`), `LV-18` `MA4` 6 fuzz targets (`#693`), and `UPD-1` `Q111` offline signing (`#651` draft); added `TEST-120`–`TEST-125` (incl. `WA13` census) and `BUG-59`–`BUG-72` as `Planned | In` (`0` misplaced `CHANGELOG.md` lines per `MA16`). Index recount: 376 items, 259 Implemented, 27 Partial and 90 Planned; 35 open items are In and 82 are Out.
- 2026-12-14: Release 0.4.10 prepared (no wire change: protocol 11 — `PROTOCOL_VERSION_CURRENT = 11`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 10`, store format 5 — `STORE_FORMAT_VERSION = 5`, MSRV `1.96`, mixes freely with `0.4.9` and master-first rolling upgrade from `0.4.8`, synced to `origin/master` `ac8c6714`, 45 merged PRs since `v0.4.9`): offline Ed25519 release checksum signing helper, pinned verifying key, and runbook (`UPD-1`/`N4`, `Q109`/`Q111`, `#651`), MCP `2026-07-28` tasks & `Q55` `wait_ms` (`AX-3a` `#691`, design `0109` `#440`) and tool annotations (`#684`), macOS/Linux worker keep-awake and power-source probes (`PWR-4` `#650`), Phase-0 decisions and MSRV `1.96` (`Q116`–`Q120` `#683`), shared `fs_safety::is_link_or_reparse` (`P1.4` `#687`/`#692`), security and isolation fixes (`BUG-55` `#694`, `BUG-57` `#686`, `BUG-58` `#689`, `BUG-60` `#696`, `BUG-61` `#697`, `BUG-66` `#703`, `BUG-67` `#702`, `BUG-68` `#701`, `BUG-71` `#698`, `BUG-72` `#700`, plus `BUG-56` `#685`), CI reliability fixes (`TEST-114` `#669`, `TEST-115` `#682`, `TEST-116` `#670`, `TEST-117` `#674`, `TEST-119` `#695`, `TEST-123` `#711`, `TEST-124` `#714`, `TEST-125` `#708`, `TEST-126` `#712`, `TEST-127` `#710`, `TEST-128` `#713`, `TEST-129` `#715`), security mutation/error-path test suites (`#666`, `#667`, `#671`–`#673`, `#675`–`#681`), and user-guide/backlog syncs (`#688`, `#699`).
- 2026-12-14: Docs Batch 3 backlog, design, release-runbook & E10 study-kit sync (`mac/docs-batch3-2026-12-14`, WB29/WB31/WB34/WB35/MC3 continuing `agent-win-2/wb18-docs-batch3-prep`, synced onto post-`#716` `origin/master` `b7ecdc02`): noted `P1.4` (`#687` & `#692` `WA5c`), `#699` (Docs Batch 2), and `0.4.10` (`#716`, `#651` `UPD-1` `Q111` offline signing); marked `BUG-55` (`#694`), `BUG-56` (`#685`), `BUG-60` (`#696`), `BUG-61` (`#697`), `BUG-66` (`#703`), `BUG-67` (`#702`), `BUG-68` (`#701`), `BUG-71` (`#698`), `BUG-72` (`#700`), `TEST-123` (`#711`), `TEST-124` (`#714`), `TEST-125` (`#708`), `TEST-126` (`#712`), `TEST-127` (`#710`), `TEST-128` (`#713`), and `TEST-129` (`#715`) Implemented; added `TEST-126`–`TEST-132` and `BUG-73`–`BUG-124` neutral rows; included `WB34` E10 study-kit doc fixes and `MA27`/`WB35` Windows releaser polish in `docs/guides/cut-a-release.md`. Index recount: 435 items, 275 Implemented, 27 Partial and 133 Planned; 78 open items are In and 82 are Out.
- 2026-12-14: Docs Batch 4 backlog, guides, USB kit, E10 study pack & release-runbook sync (`agent-win-2/docs-batch4-2026-12-15`, WD4/WD5/WD7/MC10/V-D3/V-D4/V-D8/V-M5/V-W4/V-M6 on `master @ 2d26edc9`): marked `TEST-118` (`#690`), `TEST-121` (`#705`), `BUG-122` (`#717`), `BUG-135` (`#722`), and `BUG-136` (`#719`) Implemented (noting `#725` `RUSTSEC-2026-0675` lockfile update); updated `LV-18` for merged `#693` (`MA4` 6 network fuzz targets); linked open `#720` (`BUG-137`), `#721` (`BUG-106`/`117`/`121`), `#723` (`BUG-94`/`110`), `#726` (`BUG-118`), and `#727` (`BUG-168`); added neutral `BUG-125`–`BUG-171` and `TEST-133` rows; added `docs/guides/troubleshooting.md` (`V-D8`), `docs/study/2026-11-adopt-1/measurement-sheet.md` + `facilitator-sheet.md` fixes (`V-D4`), `V-M5` `ADOPT-4` recorded `v0.4.10` guides, `MC10` `v0.4.10` lessons in `docs/guides/cut-a-release.md`, `WD5`/`V-W4`/`V-M6` clean-install & guide fixes, `WD7` USB setup kit notes in `packaging/usb/README.md`, `design 0118` `Q111`/`#651` sync, and bumped remaining `0.4.9` -> `0.4.10` guide/study version lines. Index recount: 483 items, 280 Implemented, 27 Partial and 176 Planned; 121 open items are In and 82 are Out.
- 2026-12-22: Rows compared with GitHub and `CHANGELOG.md`. Marked Implemented: `TEST-120` and the 36 `BUG` items that merged between 2026-12-14 and 2026-12-22. `TEST-122`, `TEST-130` and `TEST-133` were finished on their branches in the middle of December without a pull request and land with this change. The other 67 open `BUG` items name a plain branch, and none of their fixes is on `master`: the owner stopped that work on 2026-12-20.
- 2026-12-22: Reviewed 67 `BUG` items and `TEST-131`, `TEST-132`, whose fixes were on plain branches. 27 land with this change, 11 of them only in part; the row names the part. 42 are dropped: most add checks of links and file types on files that only the user can change, and several would refuse a normal setup such as a linked configuration folder.
- 2026-12-23: Release 0.5.1 prepared (no wire change: protocol 12, window `11..=12`, store format 6, mixes freely with `0.5.0`): the bug fixes merged since `v0.5.0`, including the 27 items of the entry above, the USB kit update fixes and shorter guides. Pull request 748 (`sysinfo` 0.40) is left for the release after.
