# 0088: Evaluation of 2026-11-17 and what finished means

Status: Accepted (plan; builds nothing; the owner decided Q82 and Q83 on 2026-11-17)
Created: 2026-11-17    Updated: 2026-12-23

## Summary

This record scores the project on ten criteria at `master` `16b2a38`, after release `0.4.0`. It
then states one exit check per criterion. Together the ten checks are what "finished" means for
the purpose of Q1 in [ROADMAP.md](../ROADMAP.md) (Q82, decided on 2026-11-17). Most of the work that
reaches them already has an item. Three new items are proposed, and nine items that exist only in
other design records are named for the backlog. Eight of the ten checks need a step that only the
owner can take. Nothing in the product changes in this record.

## Context

### Why this record exists

[ROADMAP.md](../ROADMAP.md) orders the work, and the Index of [BACKLOG.md](../BACKLOG.md) has 166 rows on
2026-11-17, 47 of them Planned and 13 Partial. Neither document says at which point the project is finished. The
phases continue through scale out, an ecosystem and an open compute network, and 41 decisions for
the owner are open (37 in the table of the roadmap, and Q60 to Q63 in
[design 0067](0067-multi-node-llm-serving-and-admission.md)). A reader cannot tell the work that
completes the project from the work that grows it.

### Method

The evaluation was made on 2026-11-17 by a reviewing session that read the repository at
`origin/master` `16b2a38`, the CI runs through the `gh` command, and the public counts of the
repository. It ran no test and no cluster. A score is the reviewer's judgment on a scale of 0 to
10. A number in the evidence column is a count, and "Test plan" below gives the command that
produced it.

### Scores

| # | Criterion | Score | Evidence |
|---|---|---|---|
| 1 | Architecture and design | 8 | Four crates with one shared contract (`crates/core`). A versioned wire protocol with a one-version window ([design 0083](0083-one-version-window.md)). 81 design records |
| 2 | Documentation | 8.5 | `README.md` states its limits (delivery at least once, one master). `docs/BACKLOG.md` has 3,629 lines, and the text of its 106 Implemented items stays in it |
| 3 | Tests and CI | 7 | 2,411 test attributes and 99,994 lines of test files. CI on Linux, macOS and Windows, three fuzz targets, a release skew job. Of the last 60 runs for pushes on `master`, 35 passed, 13 failed and 12 were cancelled |
| 4 | Security | 7 | A secret handshake and ChaCha20-Poly1305 records (`crates/core/src/cluster_auth.rs`), keys per machine (`crates/core/src/noise_auth.rs`), task isolation on three systems (`crates/worker/src/isolation.rs`). No review by a person outside the project. 290 lines contain `unsafe`, 125 of them in `isolation.rs` |
| 5 | Releases and operations | 7 | Six releases since 2026-11-09, each with archives, a changelog and upgrade notes. One master and no failover. No run across two real networks is recorded |
| 6 | Code maintainability | 6.5 | 177,133 lines under `crates/*/src`. A CI check caps the production part of a source file at 3,000 lines (MAINT-1), and three files are on its allowlist. 100 `#[allow(...)]` attributes, 44 of them `clippy::too_many_arguments` |
| 7 | Performance and scale | 6.5 | Scripted numbers in [benchmarks/grid](../../benchmarks/grid/README.md): 1000 simulated workers on loopback, and a two-machine offload. TEST-24 and TEST-25 are Planned, so no record shows a large transfer between machines or a run of 24 hours ([design 0065](0065-large-transfer-and-long-run-tests.md)) |
| 8 | Feature completeness | 6 | The path of command tasks, files, workspaces and MCP is Implemented. Bet A of [design 0056](0056-frontier-program.md), the work that serves the purpose of Q1 most directly, has shipped in no release. The Android app does not build (AND-1), and the model tier of the 3D pipeline is a stub |
| 9 | Stewardship | 4 | 1,235 commits in 59 days, all by one person with coding agents, apart from 3 by a dependency bot. The release runbook with a second releaser (LV-15) and the governance files (LV-14) are Planned |
| 10 | Users | 2.5 | 6 stars, 0 forks and 0 open issues on 2026-11-17. No session of the study of first use has run (ADOPT-1, Q37) |

The first seven criteria describe the engineering, and the last three describe the project as
something other people use. The gap between the two groups is the main finding.

### What the CI runs show

The 60 runs cover 2026-11-15 to 2026-11-17 at 09:45 UTC.

- 2026-11-16: 18 passed, 10 failed and 12 were cancelled. The section "Stability" of the roadmap
  already describes these runs.
- 2026-11-17: 9 passed and 2 failed. Neither failure is a failing test. In run `44036878952` the
  job `fuzz (tree_manifest)` could not download the pinned nightly toolchain. In run `44034218213`
  the test step of `workspace tests (windows-latest)` ended three minutes after the job started,
  with exit code `-1073741502`.
- The cancelled macOS jobs of 2026-11-16 have no item, as the roadmap notes.

## Goals

- G1: One page states what "finished" means, as checks that a reader can run or look up.
- G2: Each check names the items that reach it and who holds the next step.
- G3: Work without an item is named, with a proposed item.
- G4: The work outside "finished" is listed, so it is not counted as open work for completion.

## Non-goals

- This record adds no row to the BACKLOG Index. The owner accepted Q82 on 2026-11-17, so the
  items of D4 enter the backlog in a change of their own, each with files and a check.
- It reopens no decision the owner has taken, and it moves no phase of the roadmap.
- It is not a second roadmap ([ROADMAP.md](../ROADMAP.md) stays the only one, DOC-10). It orders
  only the items inside the stop line of D1.
- The scores are not a measure to optimise. The exit checks are.

## Design

### D1 The stop line

The purpose is decision Q1: a coding agent runs builds and tests on the machines its owner already
has. The project is finished when the ten exit checks of D2 hold. Work that no check needs is
growth. It keeps its place in the roadmap and is not counted as open work for completion:

| Outside the stop line | Items |
|---|---|
| Scale out, Phase F | SCALE-3 to SCALE-6 |
| Product and ecosystem, Phase G | ECO-1, ECO-3, ECO-5 to ECO-8, REAPI-1. ECO-2 is CACHE-1 and is inside the line |
| An open compute network, Phase H | NET-1 to NET-8 |
| Bets B to E of design 0056 | The items of those bets |
| Language models and training | Designs 0038, 0045, 0061, 0062 and 0067, and release `0.6.0` (language model serving moved there from `0.5.0` by Q101 on 2026-11-26) |
| The Android app | AND-1 to AND-4 |
| 3D and the Agent Mesh | 3D-2, 3D-3, MESH-2, MESH-3 |
| Checkpoints for process tasks and a GPU kernel | FEAT-5, FEAT-9 |

`README.md` already states the limit that each of these leaves (its platform table and its table
of limits). A single master stays a stated limit: `--state-dir` makes a restart lossless, and
failover is SCALE-4.

### D2 Exit checks

| # | Criterion | Exit check | Items | Next step is held by |
|---|---|---|---|---|
| E1 | Architecture and design | Holds today. Kept by the rules that exist: a design record per change, and the wire layout tests (`crates/core/src/wire_layout_tests.rs`) | None | Nobody |
| E2 | Documentation | `docs/BACKLOG.md` shows the open items inside the stop line first, and the text of Implemented items is in an archive file. No decision that an item inside the stop line needs is open | DOC-11 (new) | Agents, then the owner (the decisions that those items need, such as Q57 and Q59) |
| E3 | Tests and CI | The exit check of Q80 in the roadmap: every flaky test has an Implemented item with its loop of runs, TEST-24 and TEST-25 each have one dated record, and `master` has seven days of runs for pushes in which no test fails. In the same seven days no job is cancelled, or a record names what cancels them | TEST-23, TEST-29, TEST-32, TEST-41 to TEST-47, TEST-24, TEST-25, CI-1 (new) | Agents. The owner for TEST-24 and TEST-25 (Q57) |
| E4 | Security | Every parser of untrusted bytes has a fuzz target in CI (measure M10 of [design 0058](0058-lasting-value.md)). Every `unsafe` site has a `SAFETY:` comment and the lint is a required check (M11). Release archives carry provenance that verifies (M12). `members revoke` closes every lane of a member (ENROLL-1c, [design 0051](0051-machine-identity-and-invites.md)). SEC-16 has a cause on record | LV-1, LV-4, LV-5, ENROLL-1c, SEC-16 | Agents. The owner for LV-5 and SEC-16 |
| E5 | Releases and operations | One run across two real networks is recorded for the link report and for the USB kit | LINK-1, USB-1c ([design 0053](0053-usb-setup-kit.md)) | The owner (a second network) |
| E6 | Code maintainability | `scripts/rust-file-size-allowlist.txt` has no entry | MAINT-2 (new) | Agents |
| E7 | Performance and scale | The record of TEST-25 shows that memory, handles and disk level off over 24 hours, and the record of TEST-24 shows a file of 8 GiB arriving intact between two machines | TEST-24, TEST-25 | The owner (Q57, Q59) |
| E8 | Feature completeness | A release ships AX-1, AX-2, AX-3 and CACHE-1, with a record of one call from a coding agent that tests a change on macOS, Windows and Linux. The Android phone of lighthouse run L1 is outside this check (D1) | AX-1 to AX-3, CACHE-1 | The owner first (ADOPT-1 comes before AX-1, Q37) |
| E9 | Stewardship | Proof run V3 of design 0058 is recorded: a second person cuts a release from the runbook alone, and its archives verify. The governance files exist | LV-14, LV-5, LV-15 | The owner (a second person) |
| E10 | Users | The second round of the study of first use is recorded with measures M15 to M17 of [design 0059](0059-first-users.md), and at least one participant ran a task of their own again within 14 days | ADOPT-1 to ADOPT-4 | The owner (Q37, decided on 2026-11-11; no session has run) |

An independent security review (LV-6) is not part of E4, because it depends on people and money
outside the project (Q34). Without it, the security of the grid rests on the project's own tests.
`docs/SECURITY.md` should say so until a review is published.

### D3 Order

The order follows the roadmap. The three parts of step 1 have no dependency on each other and
start now.

1. In parallel:
   - The open test items of E3, and CI-1. Agents hold them, and they are the content of the
     stability release (Q80).
   - The first round of ADOPT-1. The owner holds it, it needs nothing built, and its result may
     reorder every later step. It is the longest wait on the path: E8 and E10 both start from it.
   - LV-14 and DOC-11. Both are small and change no code.
2. TEST-24, then TEST-25, on the owner's machines (Q57). They close E7 and the last part of E3.
3. The stability release, when the exit check of Q80 holds.
4. The items that are in a design record only enter the backlog, each with files and a check (D4).
5. AX-1 to AX-3 and CACHE-1, then the release that carries them and the record of E8.
6. LV-4 and MAINT-2, beside step 5. `crates/worker/src/isolation.rs` is in both: it is the largest
   production file and holds the most `unsafe` lines, so one pass serves E4 and E6.
7. LV-5, then LV-15 with a second person (E9), and the two-network run of E5.
8. The second round of ADOPT-1 (E10).

Language model serving (release `0.6.0` since Q101; it was `0.5.0` when this record was written) is outside the stop line. The items of step 5 may start
before it ships, as soon as the first round of ADOPT-1 is recorded (Q83, decided on 2026-11-17).

### D4 Work without an item

Three items are new. Their texts are in "Work items" below.

Nine items exist in a design record and in no row of the BACKLOG Index. A check of D2 needs each
of them:

| Items | Where their text is | Check |
|---|---|---|
| ADOPT-1 to ADOPT-4 | [Design 0059](0059-first-users.md) | E10 |
| AX-1 to AX-3 | [Design 0056](0056-frontier-program.md) | E8 |
| LV-4, LV-15 | [Design 0058](0058-lasting-value.md) | E4, E9 |

ENROLL-1c is named in the status log of the backlog and has no row of its own; it is part of
ENROLL-1, which is Partial.

### D5 How this record is kept

The scores are a snapshot and are not updated. When a check of D2 holds, a line in the status log
below names the record or the run that shows it. The record moves to Implemented when all ten
lines exist.

## Compatibility

None. No wire format, flag, port or default changes.

## Security

None. The record adds no input and no code. E4 lists the open security work.

## Test plan

The counts of "Scores" come from these commands, run on a development machine in a checkout of
`master`:

```bash
git ls-files 'crates/*/src/*.rs' | xargs cat | wc -l                      # lines under crates/*/src
git ls-files 'tests/*.rs' 'crates/*/tests/*.rs' | xargs cat | wc -l       # lines of test files
git grep -cE '#\[(tokio::)?test' -- crates tests | awk -F: '{s+=$NF} END{print s}'   # test attributes
grep -rn 'unsafe ' --include='*.rs' crates/*/src | wc -l                  # lines that contain `unsafe`
grep -rnE '#!?\[allow\(' --include='*.rs' crates | wc -l                  # allow attributes
git rev-list --count HEAD                                                 # commits
gh run list --branch master --workflow CI --event push --limit 60 --json conclusion,createdAt
gh repo view --json stargazerCount,forkCount
```

Each exit check of D2 names its own evidence: a record with a date, a file, or a count of CI runs.

## Work items

The three items are in [BACKLOG.md](../BACKLOG.md) since 2026-11-17, as part of its Phase 13, with
their full text. The backlog is the place where their status is kept.

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| CI-1 | Keep runs for pushes on `master` from ending red or cancelled without a failing test | `.github/workflows/ci.yml`, `docs/guides/multi-agent-collaboration.md`, a new `scripts/ci_push_runs.py` | The "Done when" of CI-1 in [BACKLOG.md](../BACKLOG.md): a rule that no agent cancels a run for a push, a script that classes each run that is not green, and a cause or a retry for the two failures of 2026-11-17 (runs `44036878952` and `44034218213`) | Implemented (PR #306) |
| MAINT-2 | Bring the last three files under the size cap | `crates/worker/src/isolation.rs` (5,346 production lines), `crates/cli/src/mcp.rs` (3,692), `crates/cli/src/mode_cli.rs` (3,240), `scripts/rust-file-size-allowlist.txt` | The allowlist has no entry, `ox-mode test size` passes, and `crates/core/tests/data/wire_layout.txt` is unchanged | Implemented (PRs #323, #325, #331) |
| DOC-11 | Make the backlog show open work first | `docs/BACKLOG.md`, a new `docs/BACKLOG-ARCHIVE.md` | The Index marks which open items are inside the stop line of D1. The text of every Implemented item is in the archive file, and each Index row still links to its text. Every relative link resolves (`ox-mode doc verify`) | Implemented (PR #322) |

## Decisions

The owner decided both in chat on 2026-11-17, at the recommended default.

| ID | Question | Decision |
|---|---|---|
| Q82 | Are the ten exit checks of D2 the meaning of "finished", so that the items of D4 enter the backlog and the work of D1 is not counted as open work for completion? | Yes, decided by the owner on 2026-11-17 |
| Q83 | May AX-1 to AX-3 and CACHE-1 start as soon as the first round of ADOPT-1 is recorded, whether or not release `0.5.0` has shipped? | Yes, decided by the owner on 2026-11-17. They serve the purpose of Q1, and no item of `0.5.0` is in the backlog yet. The release numbers follow what merges (design 0076, D1) |
| Q116 | Do items added after 2026-11-17 (TRAY-1 to TRAY-4, UPD-1, PWR-3, PWR-4, BUG-22, BUG-49, CI-3) count as inside the stop line of D1? | No, decided by the owner on 2026-12-12. Feature freeze until `0.5.0`: no new feature and no new design record (see [ROADMAP](../ROADMAP.md), Q116) |
| Q120 | Do TEST-24 (8 GiB between two machines, 2026-11-24) and the 24-hour loopback soak of TEST-25 on Windows (2026-12-05) meet E7? | Yes, decided by the owner on 2026-12-12; the three-machine soak is not rerun |

## Status log

- 2026-11-17: Draft written from an evaluation of `master` `16b2a38`. No exit check beyond E1 holds.
- 2026-11-17: The owner decided Q82 and Q83 at the recommended default. Status set to Accepted.
  The items of D4 and the three new items are not in the BACKLOG Index yet.
- 2026-11-17: The twelve items of D4 entered [BACKLOG.md](../BACKLOG.md) as Phase 13, all Planned.
  The cause of the cancelled runs of 2026-11-16 was read from the job annotations while CI-1 was
  written: the owner's account cancelled twelve runs, and no hosted macOS runner acquired the jobs of
  six others. CI-1 now asks for a rule and a script instead of the search.
- 2026-12-05: Synced Work items table with [BACKLOG.md](../BACKLOG.md): `CI-1` (PR #306), `MAINT-2` (PRs #323, #325, #331), and `DOC-11` (PR #322) are `Implemented`.
- 2026-12-12: E6 holds: `scripts/rust-file-size-allowlist.txt` has no entry, so `ox-mode test size`
  checks every file against the cap of 3,000 lines. E7 holds by Q120 (TEST-24 on 2026-11-24, TEST-25 on 2026-12-05).
  By Q116 the items added after this record (TRAY-1 to TRAY-4, UPD-1, PWR-3, PWR-4, BUG-22, BUG-49,
  CI-3) are outside the stop line, and no new feature or design record starts before `0.5.0`.
  `docs/SECURITY.md` now says that no independent review has been published. Checks that hold:
  E1, E6, E7. Open: E2 to E5, E8 to E10.
- 2026-12-13: E3 root-cause audit of the 9 red `master` push CI runs of 2026-12-08 completed (16 hosted macOS arm64 runner-not-acquired cancellations during the 15:26/15:42 batch merges; 4 real test failure jobs: 2x `TEST-114` fixed by `#669`, plus newly claimed `TEST-118` and `TEST-119`), `TEST-103` marked Implemented (`#500`, `8/8` CI endurance + `20/20` local loop), and `docs/BACKLOG.md` Index synced (`TEST-111`, `TEST-113`–`TEST-119`, `BUG-54`–`BUG-57`; 355 items: 255 Implemented, 27 Partial, 73 Planned; 18 open In, 82 open Out). Checks that hold remain E1, E6, E7; open remain E2 to E5, E8 to E10.
- 2026-12-13 (Docs Batch 2): `AX-3a` (`#691`, MCP `tasks/*` lifecycle), `BUG-57` (`#686`), `BUG-58` (`#689`), and `TEST-119` (`#695`) merged on `master`; `TEST-104` (`#513`) marked Implemented; `MA9` fuzz soak completed across all 13/13 targets (`138.14M` ASan execs, 0 crashes) and `WA13` 344-run CI census filed `TEST-123`–`TEST-125`; `docs/BACKLOG.md` Index synced to 376 items (259 Implemented, 27 Partial, 90 Planned; 35 open In, 82 open Out). Checks that hold remain E1, E6, E7; open remain E2 to E5, E8 to E10.
- 2026-12-22: E8 holds. `v0.5.0` contains AX-1, AX-2, AX-3 (AX-3a and AX-3b) and CACHE-1; the merge commits
  of their pull requests are ancestors of the tag. The record is the live MCP call of 2026-11-24 in
  [BACKLOG-ARCHIVE.md](../BACKLOG-ARCHIVE.md) (AX-1): one `submit` with a matrix ran the unit tests of
  `rusty_grid_core` on macOS, Windows and Linux, and all three cells passed. Its limits: it ran on a build of
  `0.4.4`, not on the release; the Linux worker was a container on the Mac, so three workers were two
  machines; all workers ran with `--isolation off`; and no raw output was kept. Checks that hold: E1, E6,
  E7, E8. Open: E2 to E5, E9, E10. E2 to E5 were not checked again on this date.
- 2026-12-23: E2, E3 and E4 checked at `b6026fa4` (the head of pull request 787, `master` `ed52b044`). E2
  holds after the changes of the same day, E4 after the fuzz targets added after that check, and E3 after the
  Windows loops of the same evening (on `master` `f6f27ffa`). Checks that hold: E1 to E4 and E6 to E8.
  - E2 holds. The Index of [BACKLOG.md](../BACKLOG.md) lists the eight open items inside the stop line
    first. The text of every Implemented item that had one in that file is in
    [BACKLOG-ARCHIVE.md](../BACKLOG-ARCHIVE.md): 40 texts moved, word for word. No open decision of the
    owner that an open item inside the line needs was found.
  - E3 holds. Recorded on 2026-12-23, 0 failures: on Windows, 20 plain and 20 loaded runs each of the tests of
    `TEST-121`, `TEST-123`, `TEST-124` and `TEST-133` (10 busy processes on 20 logical CPUs, which did not
    change the run times, so a moderate load); on macOS, 20 plain and 20 loaded runs each of the tests of
    `TEST-120`, `TEST-122` to `TEST-124`, `TEST-128` to `TEST-130` and `TEST-133`; in a Linux aarch64
    container, the same for the unit tests of `TEST-120` and `TEST-122`. The update test of `TEST-120` has no
    release target there; on Linux x86_64, none of the 5 failed `workspace tests (ubuntu-latest)` jobs among
    the latest 199 completed `ci.yml` runs (from 2026-12-14) shows `ETXTBSY`. The other clauses hold.
    `TEST-24` and `TEST-25` have records (Q120). No run for a push on `master` from 2026-12-17 to 2026-12-23
    (24 completed runs, earlier attempts included) shows a failing test; the last one that does is run
    `49155186513` of 2026-12-13, first attempt (`TEST-128`). One job of run `50601939067` lost its runner and
    left no log, so what it ran is unknown. What cancels jobs is named here: no hosted macOS runner acquired
    the cancelled jobs of runs `50821504581`, `50992151990`, `51025846595`, `51048889614`, `51157735043`,
    `51202880237` and `51218659834`, and the owner's account cancelled the `ci required` job of run
    `50573408520`. `scripts/ci_push_runs.py` now reads every attempt of a run.
  - E4 holds. The 21 targets of `fuzz/fuzz_targets` are all in CI, and the table "Coverage of untrusted input" of
    [fuzz/README.md](../../fuzz/README.md) names a target for each parser of untrusted bytes, or says why a reader
    has none (`serde` only, one `split` of a status line or tag, the machine's own files). The table comes from a
    search of the entry points, not from a proof. Every crate of the workspace denies
    `undocumented_unsafe_blocks`, and `ci required` includes clippy. Provenance verifies for the archives tried:
    `gh attestation verify` with `--signer-workflow` naming `release.yml` and `--source-ref refs/tags/v0.5.0`
    passed for 5 of the 8 archives of `v0.5.0` (Windows, Windows GPU, Linux, macOS Intel and macOS Apple Silicon),
    all naming commit `49796ded`, and refused a changed copy (run by the coordinator session on this date). The
    other three have an attestation that names the same workflow, tag and commit, and were not verified. `members
    revoke` closes every lane (`cli_revoke_e2e`). SEC-16 has its cause on record.
  - E5, E9 and E10 were not checked; they need people or a second network.
