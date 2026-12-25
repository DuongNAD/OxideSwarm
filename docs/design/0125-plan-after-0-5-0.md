# 0125: Plan after 0.5.0

Status: Draft (plan; builds nothing; Q121 to Q124 are open)
Created: 2026-12-22    Updated: 2026-12-24

## Summary

Release `0.5.0` shipped on 2026-12-21 and ended the feature freeze of Q116. This record orders the
work that follows, in four steps: land what is finished, measure the main promise, watch people use
it, then ship a small `0.5.x` that removes the friction they met. Most of the work has an item
already. Four items are new. No step adds a wire change, and nothing in the product changes in this
record.

## Context

### Where the project stands

A review of 2026-12-22 read `master` at `27f9941a`. It scored the ten criteria of
[design 0088](0088-evaluation-of-2026-11-17-and-what-finished-means.md) again. A score is the
reviewer's judgment on a scale of 0 to 10.

| # | Criterion | 2026-11-17 | 2026-12-22 | What moved it |
|---|---|---|---|---|
| 1 | Architecture and design | 8 | 8.5 | A cluster upgrades one machine at a time ([design 0083](0083-one-version-window.md)) |
| 2 | Documentation | 8.5 | 7 | The volume grew faster than its upkeep. See "Drift" below |
| 3 | Tests and CI | 7 | 8 | Of the last 100 runs on `master`, 83 passed. Ten of the 17 others had only cancelled macOS jobs |
| 4 | Security | 7 | 8 | 13 fuzz targets, and `SHA256SUMS` signed offline. No review by a person outside the project |
| 5 | Releases and operations | 7 | 8 | 18 releases, and a verified update command. The binaries are not signed or notarized |
| 6 | Code maintainability | 6.5 | 6 | No file is over the size cap, but 69 functions are longer than 200 lines |
| 7 | Performance and scale | 6.5 | 6 | The recorded gain from several workers is below the project's own targets |
| 8 | Feature completeness | 6 | 8 | AX-1, AX-2, AX-3a, AX-3b and CACHE-1 have shipped |
| 9 | Stewardship | 4 | 4.5 | The governance files exist. One person still makes every release |
| 10 | Users | 2.5 | 2.5 | 9 stars, 0 forks and 0 issues. No session of ADOPT-1 has run |

The engineering is ahead of the evidence that anyone gains from it. The order below follows from that.

### The gain is not shown yet

- **Sharding.** On 2026-11-24 three workers saved 27.18 % of the wall time through `submit`, under
  the 30 % stop rule of [design 0056](0056-frontier-program.md). `oxideswarm shard` took 0.65 of the
  one-worker time, against a target of 0.5
  ([record](../../benchmarks/grid/results/2026-11-24-r2-m1-3workers-macos-windows-linux.json)).
- **That record has two weaknesses.** The Linux worker ran in Docker on the Mac and shared its cores,
  so three workers were two machines. It also predates `--build-once` with plain Cargo (pull request
  584), and the notes of AX-2 in [BACKLOG.md](../BACKLOG.md) name the repeated build step on each
  worker as the main cost.
- **Offload.** The run of 2026-11-09 timed the remote side only: 209.6 s cold and 7.6 s warm
  ([record](../../benchmarks/grid/results/2026-11-09-c-macos-arm64-to-windows-x86_64.json)). The same
  command was never timed on the laptop itself. BENCH-4 is the item for that, and it is Planned.
- **Readers do not see this.** `README.md` shows 1.37 times for the W1 sweep. The sharding result is
  only in [BACKLOG.md](../BACKLOG.md).

### People

A student team that includes the owner ran `0.4.11` on five machines from 2026-12-16 to 2026-12-18.
It reported ten problems. The fixes FLD-1 to FLD-6 and FLD-8 are in `0.5.0`. This is the first use
by people who did not write the project, and it was not observed. ADOPT-1 is still the only plan
that measures a first run.

### A close neighbour

[Remote Compilation Helper](https://github.com/Dicklesworthstone/remote_compilation_helper) (RCH)
sends the builds of coding agents to other machines over SSH. It started in January 2026 and had 77
stars on 2026-12-22. A hook in the agent rewrites the command, so the agent does not have to choose a
tool. OxideSwarm offers MCP tools, which an agent must decide to call. The parts of the RCH page read
for this record state no Windows client. [Offload](https://imbue.com/product/offload) splits a test
suite over cloud sandboxes. [how-it-compares.md](../guides/how-it-compares.md) names neither.

### Drift

Found on 2026-12-22, on `27f9941a`:

| Place | It says | The code or the release |
|---|---|---|
| `README.md`, `docs/guides/mcp-client-setup.md` | 13 MCP tools | 14: `task_logs` is missing (`available_tools` in `crates/cli/src/mcp.rs`) |
| `README.md` | Contributors can run `oxideswarm-tray` | No archive of `0.5.0` holds it: `.github/workflows/release.yml` builds `-p rusty_grid_cli` only |
| `docs/BACKLOG.md`, CACHE-1 and AX-3 | Pull requests 412 and 516 are open drafts | Both merged on 2026-12-21 |
| `docs/guides/how-it-compares.md` | The project is at `v0.4.11` | `v0.5.0` |

### A lost worker costs the full hold

A task of 6 s was running when its worker was killed with `kill -9`. A second worker was idle. The
result came 36 s after the kill. The master holds the task for `--session-resume-hold-secs` (default
30 s) so that the same worker can take it back after a short disconnect
([design 0046](0046-master-durability.md)). "Test plan" gives the commands.

## Goals

- G1: One dated record says whether offloading and sharding save time on the owner's machines.
- G2: Three to five people try the grid while the owner watches, and what they meet orders the rest.
- G3: A person who reads only the README meets no statement that the release contradicts.
- G4: The work in flight fits what one person can review.

## Non-goals

- No protocol 13, no new task type and no change to the finish line of design 0088.
- No operating-system layer for agents (the proposal of 2026-12-21 in [ROADMAP.md](../ROADMAP.md)), no
  3D work and no Android app. They wait until step 3 has its exit check.
- No model splitting of our own. [Mesh LLM](https://github.com/Mesh-LLM/mesh-llm) and
  [exo](https://github.com/exo-explore/exo) do this work in the open. Release `0.6.0` keeps the
  conditions under "Before 0.6.0 has items" in the roadmap.
- No announcement. LAUNCH-1 keeps its checklist.

## Design

The owner's other project, Lyra, goes first (owner, 2026-12-22). It has no public release yet, and its
closed test needs the owner's time now. OxideSwarm therefore runs in the background: agents do steps
1 and 2, which may overlap. Steps 3 and 4 wait until Lyra's closed test has started. Step 4 takes its
content from step 3. No step has a date.

### D1 Step 1: land what is finished

1. Bring the open pull requests under 15. On 2026-12-22 there were 30, four of them drafts. The
   reviewed ones merge as batches, as the owner approved on 2026-12-20.
2. The owner closes or keeps the old pull requests. Recommended: close 384, 488 and 511, whose content
   has shipped, is parked by Q118 or has a successor (748). Decide 515, 520 and 542 in step 4.
3. Save the uncommitted work of the main checkout (`docs/research/`, `benchmarks/agent-compute/`,
   `benchmarks/agent-sharing/` and others) on a branch of its own. No other copy was found on
   `master`.
4. DOC-12: correct every row of "Drift", publish the three-worker result in
   `benchmarks/grid/README.md` with its two weaknesses, and add RCH and Offload to the comparison. A
   test then compares the tool lists in the documents with `available_tools`, so that this drift
   fails CI.
5. Check E8 of design 0088 against the release. AX-1, AX-2, AX-3 and CACHE-1 have shipped, and AX-1
   has a live record on three operating systems. If the evidence is enough, record E8 as met.

**Exit check:** fewer than 15 open pull requests, a clean main checkout, and DOC-12 merged.

### D2 Step 2: measure the main promise

Two measurements, with the rules of [design 0093](0093-benchmarks-worth-showing.md). The reading of
the result is fixed here, before the runs.

1. **BENCH-4, offload against local work.** The arms of D3 of design 0093: the laptop alone, the
   Windows machine alone, and offload from the laptop. Each runs cold, warm and after a one-line edit.
   The record holds the CPU seconds that the laptop spends.
2. **M1 again, with `shard --build-once`,** on two physical machines, in the harness of
   `benchmarks/grid/bench_shard_r2_m1.py`. A Linux container on the Mac does not count as a machine.
   Each operating system still needs its own build, so the record names the builders.

| Result of BENCH-4 after a one-line edit | What the README leads with |
|---|---|
| Offload takes at most 0.7 of the laptop's time for both commands of W3 | Speed, with the record |
| Otherwise, and offload costs the laptop at most a tenth of its local CPU seconds | "Your laptop stays free, and the change is tested on three systems" |
| Neither | "Test on macOS, Windows and Linux with one call" only. No speed statement |

| Result of M1 | What happens to sharding |
|---|---|
| At most 0.5 of the time on one machine | The guide leads with it |
| Between 0.5 and 0.7 | The guide states the number. No more work on sharding |
| Above 0.7 | The guide says when not to shard. The stop rule of design 0056 is recorded as met |

The result is published whichever row applies (Q122). The comparisons that the owner keeps on hold
for the launch, among them one with sccache-dist, stay on hold.

**Exit check:** two dated records in `benchmarks/`, and the README changed to the row that applies.

### D3 Step 3: the first round of ADOPT-1

Nothing is built for this step. The kit is in
[docs/study/2026-11-adopt-1](../study/2026-11-adopt-1/README.md).

1. The owner asks 10 to 20 people the screening question of
   [design 0059](0059-first-users.md), D4.
2. The owner runs three to five sessions on `0.5.0`, with a cluster made for the study.
3. After 14 days the owner asks each person about repeat use (M17).
4. Each problem that stopped a person becomes an item. Problems that nobody met do not.

An agent may prepare the machines and the timer. It does not contact participants, and the records
hold labels only.

**Exit check:** the "Done when" of ADOPT-1, which is three sessions with M15 to M17.

### D4 Step 4: a small 0.5.x

The candidates below are ordered by what is known today. The study may reorder or remove them. A
candidate that changes behaviour gets its own design record first.

| Order | Item | Why | Limit |
|---|---|---|---|
| 1 | HOOK-1: an agent's cargo checks go to the grid without a tool choice | The agent must choose the MCP tool today | A spike first, see D5 |
| 2 | SCHED-6: rerun a lost task before the full hold ends when a matching worker is idle | 36 s for a task of 6 s | See D6 |
| 3 | TRAY-3: the tray app in the release archives | The README names an app that nobody can download | Per system, and only where its CI build passes |
| 4 | ECO-5: Homebrew (pull request 520, stale at `0.4.6`), then signing | The unsigned binaries trigger Gatekeeper and SmartScreen after a browser download | Signing needs accounts of the owner (Q124) |
| 5 | MAINT-3: cap the length of a function | 69 functions over 200 lines. The longest is `run_submit_with_secret_inner` with 1,008 | Move code only. One function per pull request |

**Exit check:** a `0.5.x` release with no wire change, and one participant of step 3 who installs it
without help.

### D5 HOOK-1: a spike before a feature

**What the hook can do.** A `PreToolUse` hook of Claude Code can replace the input of a tool through
`updatedInput`, and the permission rules then apply to the replaced command
([hooks reference](https://code.claude.com/docs/en/hooks), read on 2026-12-22). The page does not say
what happens when two hooks replace the same input. Codex was not checked.

**Spike.** A settings snippet and a script in a guide, with no product code. It turns `cargo test`,
`cargo check` and `cargo clippy` into `oxideswarm submit --workspace <NAME> --require-tool cargo
--wait -- <command>`.

**Rules.**

1. The hook is set up per project by the person. No installer turns it on.
2. It never answers `allow`. The person's permission rules decide.
3. Only commands whose result is an exit code and output are rewritten. `cargo build`, `cargo run`,
   `cargo fmt` and any `--fix` stay local, because their files are needed on the laptop.
4. The task goes to a worker with the laptop's operating system unless the person chose otherwise. A
   verdict from another system is a different answer.
5. When no matching worker is connected, the command runs locally and says so. After a task was
   accepted, the hook never runs the command a second time by itself.
6. Environment variables are not forwarded. A command that sets one stays local.

**Stop rule.** In ten real agent sessions, at least 80 % of the matching commands run on the grid, and
no verdict differs from a local run of the same commit. If either fails, the snippet stays a note in
the guide and HOOK-1 closes.

### D6 SCHED-6: what must stay true

The hold exists because a laptop loses Wi-Fi for some seconds and comes back with the task still
running. Ending the hold early runs such a task twice. The design record compares three options:

1. A shorter hold when a matching worker is idle. It is simple, and it wastes the first copy after a
   short drop.
2. A second copy after some seconds, while the first may still come back. The first result counts.
3. The present hold, with a line in `status` that says why the task waits.

A task with `max_retries 0` keeps "at most once" in every option. `submit --max-retries 0` and the
sleep handling of [design 0121](0121-worker-sleep-resilience.md) are part of the tests. If the record
cannot keep both, option 3 is the answer.

### D7 In parallel: the research grid

The owner's ultimate goal is a shared research grid
([design 0094](0094-road-to-a-shared-research-grid.md)). Its next step needs people, not features: the
dry run of APP-6 with two or three participants, every result verified. The Windows rehearsal on the
`0.5.0` archive passed on 2026-12-21. The full pilot with ten machines waits for ECO-9 and NET-10,
which Q118 parked. The dry run decides whether they come back.

People who take part in step 3 may be asked to join the dry run. It is a separate consent.

### D8 Who does what

| Step | Owner | Coordinator (Claude) | Coding agents |
|---|---|---|---|
| 1 | Keeps or closes old pull requests | Reviews and merges batches, writes DOC-12 | Rebase, Windows reviews |
| 2 | Leaves two machines free for the runs | Checks the records against D2 | Run the harness |
| 3 | Everything with people | Prepares the forms and reads the notes | None |
| 4 | Q123, Q124, the release tag and signature | Design records and reviews | Code |

The rule of 2026-12-20 stays: at most five open pull requests per agent, and no search for new work
when a lane is empty.

## Compatibility

None in this record. Every candidate of D4 stays on protocol 12 and store format 6. If SCHED-6 turns
out to need a message, it leaves this plan.

## Security

This record adds no input and no code. HOOK-1 moves commands that an agent chose to another machine
of the same owner, so its rules 1, 2 and 6 are requirements. Signing keys stay with the owner, as Q111
decided for `SHA256SUMS`.

## Test plan

The counts of "Where the project stands" come from these commands:

```bash
gh run list --branch master --workflow ci.yml -L 100 --json conclusion
gh pr list --state open -L 100 --json number,isDraft
ls fuzz/fuzz_targets | wc -l
```

The function lengths come from a script that counted from each `fn` line to its closing brace at the
same indent, before the first `#[cfg(test)]` of a file. MAINT-3 replaces it with
`clippy::too_many_lines`.

The lost-worker run used a debug build of `27f9941a` on one Mac, on loopback, with two workers. After
the third command the worker that held the task was killed with `kill -9 <PID>`:

```bash
oxideswarm master --listen 127.0.0.1:39188 --dashboard-port 39180 --discovery-port 0 --state-dir <DIR>
oxideswarm worker --master 127.0.0.1:39188 --name w1 --no-portal   # and a second one, w2
oxideswarm submit --master 127.0.0.1:39188 --wait -- sh -c 'sleep 6; echo survived'
```

It is one run, not a benchmark. SCHED-6 starts with a recorded measurement.

The gates of this plan are the exit checks of D1 to D4.

## Work items

The new items enter [BACKLOG.md](../BACKLOG.md) when the owner accepts Q121. The others are there and
keep their status there.

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| DOC-12 | Correct the drift of 2026-12-22 and test the tool lists | `README.md`, `docs/guides/mcp-client-setup.md`, `docs/guides/how-it-compares.md`, `docs/BACKLOG.md`, `benchmarks/grid/README.md`, a test in `crates/cli/tests/` | Every row of "Drift" is corrected, and the test fails when a tool is missing from either list | Planned |
| HOOK-1 | Send an agent's cargo checks to the grid through a hook | A guide in `docs/guides/`. Product files only after the spike | The spike has a dated record against the stop rule of D5 | Planned |
| SCHED-6 | Rerun a lost task sooner when a matching worker is idle | `crates/master/src/queue/recovery.rs`, `crates/master/src/scheduler.rs`, a design record | The record picks an option of D6. If it changes behaviour, a test shows the earlier rerun, and `max_retries 0` never runs twice | Planned |
| MAINT-3 | Cap the length of a function | `clippy.toml`, the lint step of `.github/workflows/ci.yml`, an allowlist that may only shrink | CI fails on a new function over the cap, and the three longest functions are under it | Planned |

Items this plan orders: BENCH-4, AX-2 (measure M1), ADOPT-1, TRAY-3, ECO-5, APP-6.

## Decisions for the owner

The right column is a recommended default, not a decision.

| ID | Question | Recommended default |
|---|---|---|
| Q121 | Is the order of this record the plan after `0.5.0`, and do its four new items enter the backlog? | Yes |
| Q122 | May BENCH-4 and the new M1 run now, and are they published whatever they show? | Yes. The comparisons on hold for the launch stay on hold |
| Q123 | Does HOOK-1 go past its spike before three sessions of ADOPT-1 are recorded? | No. The spike may run at any time. The feature waits for the study |
| Q124 | Does the owner get the accounts that sign the macOS and Windows binaries? | Decide after step 3. Check first what each account costs and whether it accepts an individual in the owner's country. If no participant is stopped by the warnings, it can wait |

## Risks

| Risk | Mitigation |
|---|---|
| BENCH-4 shows no gain, and the project loses its main message | D2 fixes the other message before the run. Testing on three systems does not depend on speed |
| The owner has no time for step 3, and agents fill the gap with features | Step 4 has no content of its own until step 3 has records. An empty lane stops |
| People the owner knows are kind to the project | Design 0059 records what they did, not what they said. The second round adds strangers |
| The hook gives a wrong verdict, and an agent trusts it | Rule 4 of D5, and a stop rule that allows no differing verdict |
| MAINT-3 breaks working code | It moves code without changing it, one function at a time, under the full suite |

## Status log

- 2026-12-22: Draft, written after a review of `master` `27f9941a`. The numbers 0125, Q121 to Q124
  and the four item ids were claimed on the hub (COORD-1).
- 2026-12-22: The owner chose to put Lyra first, so steps 3 and 4 wait. The spike of HOOK-1 is written
  on the branch `claude/hook-1-spike`. Its stop rule still needs ten agent sessions.
- 2026-12-22, evening: Most of step 1 is done. Pull requests 781 to 784 merged 21 reviewed changes, and
  the open ones went from 30 to 10. The old pull requests still wait for the owner.
- 2026-12-22, night: Pull requests 384, 488 and 511 are closed (owner). E8 of design 0088 is recorded as met,
  with the limits of its record. Of step 1, only the uncommitted work of the main checkout is left.
- 2026-12-24: BENCH-4 is recorded: the second row of D2 applies. After the edit, offload took 1.06 (test)
  and 1.90 (build) times as long as the Mac alone, for under 0.1 CPU seconds of the Mac. The arm `O` ran
  twice, by a rule fixed before the first run, and both runs are published. The README leads with that row.
- 2026-12-24 (UTC), later: M1 is recorded: the last row of its table applies. `shard --build-once` on two
  machines took 2.31 times as long as the Mac alone for `rusty_grid_core`. The sharding guide says when not
  to shard, and the stop rule of design 0056 D2 is recorded as met. Step 2 is done.
