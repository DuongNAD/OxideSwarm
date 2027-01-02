# 0126: a shorter hold after a closed connection (SCHED-6)

Status: Accepted for implementation (coordinator, 2027-01-02, on the owner's word to go on with the upgrades)

## Context

A task of 6 s was running when its worker was killed. A second worker was idle. The result came 36 s after the kill
([design 0125](0125-plan-after-0-5-0.md), "A lost worker costs the full hold"). The master holds the task for
`--session-resume-hold-secs` (default 30 s), so that the same worker can take it back after a short disconnect
([design 0046](0046-master-durability.md)).

The master learns of a lost worker in two ways, and today it treats them the same:

- **Closed.** The TCP connection ends with an end of file or a reset (`LaneKind::eof_reason`, `error_reason` in
  `crates/master/src/session.rs`). The other side closed the socket. Mostly the worker process has ended: a crash, a kill,
  a restart. A worker also closes the socket itself before it reconnects.
- **Silent.** Nothing arrives, and the reaper ends the session at the heartbeat timeout (`crates/master/src/reaper.rs`).
  The machine sleeps, or it lost its network. This is the case that the hold was made for.

## Goals

- G1: After a killed or crashed worker process, an idle matching worker gets the task in about 12 s, not 30 s.
- G2: A silent worker keeps the full hold. Nothing changes for sleep and for a lost network.
- G3: A task with `max_retries 0` never runs twice.

## Non-goals

- No second copy while the first may still run (option 2 of design 0125 D6). It would run a task twice at the same time in
  the normal case, and the present copy mechanism is for tasks that say they can be repeated.
- No change to the hold after a restart of the master.
- No new flag and no change to what the master announces to the worker.

## Design

### D1 The hold depends on how the connection ended

`sweep_worker_tasks` gets the cause as a value, not as text: `DisconnectCause::{Closed, Silent}`. The hold is:

| Cause | Hold |
|---|---|
| `Silent` | `session_resume_hold`, as today |
| `Closed` | `min(session_resume_hold, CLOSED_CONNECTION_HOLD)`, with `CLOSED_CONNECTION_HOLD = 12 s` (D2) |
| `Closed`, and the task has no retries (`zero_retries_for`) | `session_resume_hold`, as today |

`Closed` is an end of file on the `LaneKind::Unified` lane (TCP), or a read error of kind `ConnectionReset`, `ConnectionAborted`,
`BrokenPipe` or `UnexpectedEof` on it. Everything else is `Silent`: QUIC lanes, a failed decryption, a write error, the
reaper. When in doubt, the cause is `Silent`. The cause is never derived from the reason string.

`--session-resume-hold-secs 0` still means no hold. A value under 12 s is used as it is.

### D2 Why 12 s, and a shorter pause before the worker dials (decided again on 2027-01-02, after T6)

The first number was 10 s. T6 on macOS (five runs each, default hold and back-off) showed that it is too short together
with the back-off of the worker: the dials come at about 0.5, 1.5, 3.5, 7.5 and 15.5 s. After a cut of 2 s and 5 s the
first copy survived 5 of 5 times; after 9 s, 0 of 5 times, because no dial falls between 9 s and the end of the hold.

A longer hold would pay for the back-off of the worker with the time of everybody else. So the worker changes too:

- **Worker:** in the resume window after a lost connection (`resume_deadline` is set in `crates/worker/src/client.rs`; 15 s
  with the defaults) the pause before a dial is at most 1 s (`RESUME_DIAL_PAUSE_MAX`), with the jitter as today. This
  holds for every worker, with or without running tasks: an idle worker is then back soon after a restart or a handover of
  the master too. After the window the back-off is as today (up to 10 s). The minimum after a refused secret
  (`delay_hint`) stays. So this is at most about 15 dials for each lost connection.
- **Master:** 12 s. A worker that was cut off for 9 s dials again at the latest at about 10.2 s; the rest is the handshake.

The time from a kill to the result becomes about 18 s (now 36 s). T6 has to show 5 of 5 for 2 s, 5 s and 9 s. Do not change
the lengths in T6. T6 is a measurement (30 runs): its tests are `#[ignore]`d with the command in a comment, and T4 covers the
short cut in CI. A worker of 0.5.1 keeps its long pauses: a cut of up to about 7 s is covered, after that D3 applies.

The handover of the master (design 0127) needs the same short pause.

### D3 What a wrong guess costs

A worker that is alive behind a closed connection and comes back after more than 12 s finds its task given to another
worker, and its own copy is cancelled. The first copy's work is lost. The result is still right and there is one result.
This is what happens today after 30 s. If no other worker took the task, `readoptable_by` lets the first worker take its
running copy back, as today.

A wrong guess also charges one failover. A connection that is cut again and again by a proxy uses up `max_failovers`
sooner than today. The reference entry of `--session-resume-hold-secs` says so.

### D4 Say why a task waits: left out

The state of a held task stays `Queued`. The first version of the branch wrote the sentence "waiting up to N s for worker X to
come back" into `state_name`. That field is the `"state"` of `status --json` and of the MCP tools, and programs compare it
with `Queued`, `Running` and so on; clients of 0.5.1 would get the sentence too. A field of its own is a change of the
protocol, so it waits for the next one. The master says it in its log.

## Compatibility

Protocol 12 and store format 6 stay. The change is in the master, and in the
pause of the worker (D2). A worker of any supported version works with it: it may come back during its own grace window and is told to cancel a task that moved.

## Security

No new input. Somebody who can reset a worker's TCP connection could already end its session. They now move a task after
12 s instead of 30 s.

## Test plan

Baseline first, on the commit without the change: `submit --wait -- sh -c 'sleep 6; echo survived'` on a loopback master
with two workers, `kill -9` of the worker that holds the task after the third second, ten runs. Write down each time from
the kill to the result. Repeat the same after the change.

- T1. Closed, default hold, second worker idle: the task is queued for others after `CLOSED_CONNECTION_HOLD` and not
  before. Use the paused clock of the queue tests or assert the stored deadline. Do not assert a wall-clock window.
- T2. Silent (reaper): the stored deadline is the full hold.
- T3. Closed with `max_retries 0`: the deadline is the full hold, and the task ends as failed without a second run.
- T4. Closed, and the worker comes back with `ResumeSession` inside the short hold: it takes the task back, no failover is
  charged, and the task ran once.
- T5. Closed, the hold ends, another worker has the task, the first worker comes back: it gets the cancel, and there is
  one result.
- T6. End to end: a live worker whose connection is cut by the test proxy for 2 s, 5 s and 9 s, in the two forms "closed"
  and "no packets". Five runs each. Count how often the first copy survives.
- The existing tests of `worker_sleep_resilience_e2e`, `master_restart_recovery`, `net9a_contributor_controls`,
  `queue/recovery_tests.rs` and `server/persistence_tests.rs` pass without an edit. If one must change, stop and report it.

## Work items

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| SCHED-6 | The cause of a disconnect decides the hold | `crates/master/src/session.rs`, `reaper.rs`, `server/client_and_members.rs`, `server/tasks_and_blobs.rs`, `queue.rs`, `queue/lifecycle.rs`; the dial pause in `crates/worker/src/client.rs` (D2); `docs/reference.md` (`--session-resume-hold-secs` and its variable); a line in design 0046 | T1 to T6 pass, and the median time from the kill to the result falls from about 36 s to about 18 s | Planned |

## Risks

| Risk | Mitigation |
|---|---|
| A router or a VPN resets idle connections of live workers | The worker reconnects within the short hold (T6). The cost of a miss is one wasted copy |
| The queue code is the most sensitive part of the master | One value is added to one function. No other path changes, and the existing tests stay as they are |

## Status log

- 2027-01-02: Written by the coordinator. Number 0126 claimed on the hub. Option 1 of design 0125 D6 in a narrower form:
  the hold is shorter only when the connection was closed.
- 2027-01-02: `mac-ag` stopped at T6 as asked and reported the table (baseline: median 36.082 s, ten runs). The coordinator
  chose 12 s and a dial pause of at most 1 s while the worker has something to resume (D2). T1 to T5 had passed.
- 2027-01-02: Measured at `285be9bc` on macOS: median 18.136 s (before 36.082 s), T6 30 of 30. The coordinator read the
  branch: D1 and D2 are right. D4 is taken out, and D2 now says that the short pause holds for idle workers too.
