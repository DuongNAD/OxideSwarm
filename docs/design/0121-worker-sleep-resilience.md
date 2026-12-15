# 0121: Worker Sleep Resilience, Wake Detection, Pre-Sleep Notice, and Keep-Awake (PWR-1 to PWR-4)

Status: Implemented (`PWR-1` `#635`, `PWR-2` `#636`, `PWR-3` `#637`/`#644`, and `PWR-4` Windows `#645` shipped in `v0.4.9`; `PWR-4` macOS/Linux `#650` merged on `master`; counted Implemented under `Q116`)
Created: 2026-12-06    Updated: 2026-12-13

## Summary

Makes contributor laptops safe to put to sleep mid-task so every running task finishes **exactly once** (on that machine or another) with no terminal failure visible to the user, without changing the Protocol 10 wire format, requiring elevation, or altering OS power settings. Covers four coordinated work items on top of `BUG-53` (merged in PR `#628`): a cross-platform sleep simulation harness (`PWR-1`), wall-clock vs monotonic wake detection (`PWR-2`), OS pre-sleep `Disconnecting` notices (`PWR-3`), and an opt-in keep-awake-while-working assertion (`PWR-4`, `Q115` decided by the owner on 2026-12-07: on only while a task runs on mains power, never on battery, tray toggle `"Keep awake while working"` default on).

## Context

Contributors run OxideSwarm workers on laptops that routinely enter sleep (lid close, idle sleep timer, Modern Standby `S0ix`).

On 2026-12-06 (`16:38:11Z -> 16:43:28Z`, `318 s`), a live 3-machine LAN run observed a Windows 11 laptop (`dell-w1`, `0.4.8 @ 93664f53`, PID `13060`, `--isolation fs --workspaces`) entering real Modern Standby (`Kernel-Power 506/507`) while executing task `d7dace4c`:

- The cluster kept flowing (`total_tasks` `994 -> 1021`), and on wake `dell-w1` automatically reconnected in `2.6 s` with the same PID and passed a subsequent probe task (`b51cd422`, `Exit Code: 0`, `128 ms`).
- However, in-flight task `d7dace4c` ended as a terminal failure (`Exit Code: 1`, `4 ms`) because of **`BUG-53`**: on reconnect the master sent `CancelTask(d7dace4c)` followed immediately by `AssignTask(d7dace4c)`; `handle_cancel_task` (`crates/worker/src/client/tasks.rs:952`) removed the entry from `active_task_table` without waiting for child/sandbox teardown, so `AssignTask`'s `retire_previous_run` missed the dying run and `Sandbox::create` hit `"Sandbox directory already exists"` while `.locks/<id>.lock` was still held.

Auditing the worker lifecycle (`crates/worker/src/heartbeat.rs`, `crates/worker/src/client.rs`, `crates/worker/src/client/session.rs`, `crates/worker/src/client/tasks.rs`) revealed four additional gaps beyond `BUG-53`:

1. **No deterministic sleep test harness (`PWR-1`).** Automated tests and coding agents must never put a host machine to sleep, hibernate, reboot, or edit OS power plans or wake timers (Rule `O-R5`). Existing disconnect tests close sockets with TCP FIN/RST or kill workers outright; none freeze both the worker and its task process tree while silently black-holing the TCP link for `30 s`–`5 min`.
2. **Wake-clock blind spot on macOS and Linux (`PWR-2`).** `IoClock` (`crates/worker/src/heartbeat.rs:225`) measures silence with `std::time::Instant`. Unlike Windows `QueryPerformanceCounter`, `Instant` stops advancing during system sleep on macOS (`CLOCK_UPTIME_RAW`) and Linux (`CLOCK_MONOTONIC`). After an 8-minute sleep, `session.clock.silence()` still reports `< 1 s`, so the worker trusts a dead socket until `dead_after` (`4 × heartbeat_interval`, or up to `4 × 60 s` under adaptive keepalive) or TCP keepalive expires—and then grants a full `session_resume` grace window (`crates/worker/src/client/session.rs:1844`) even though the master already expired the hold window minutes earlier.
3. **No OS pre-sleep notice (`PWR-3`).** Desktop workers do not subscribe to OS suspend notifications, so the worker disappears silently and forces the master to wait out the full heartbeat timeout before requeuing tasks, missing the chance to flush final checkpoints (`FEAT-5`, `drain_active_tasks_for_shutdown` in `crates/worker/src/client/tasks.rs:1223`) and send the existing `WorkerMessage::Disconnecting` frame (`crates/core/src/protocol.rs:334`). Android already has an equivalent hook (`AND-3`, `set_evacuation_reason_hook` in `crates/worker/src/client.rs:135`).
4. **No idle keep-awake while working (`PWR-4`).** On AC power, a laptop running a long build or sweep still enters idle sleep mid-task because the worker holds no OS idle-sleep assertion while `active_tasks > 0`.

## Goals

- **G1.** Every task running on a worker machine that sleeps finishes **exactly once** (re-adopted on that worker if within the resume window, or requeued onto another worker) with **zero terminal failure** visible to the submitter and **zero duplicate results** accepted by the master.
- **G2.** Provide a cross-platform, deterministic sleep-simulation harness (`PWR-1`) that runs in Linux, macOS, and Windows CI without sleeping the host, without elevation, and without leaking frozen processes.
- **G3.** Detect system wake on macOS and Linux (and any OS where `SystemTime` jumps ahead of `Instant`) within one watchdog/heartbeat tick (`PWR-2`), immediately drop the stale connection, adjust session-resume grace by the slept duration, reconnect without backoff, and log the wake jump with the next `Register`.
- **G4.** React to OS pre-sleep notifications on Windows, macOS, and Linux (`PWR-3`) by draining/checkpointing active tasks within a strict bounded time budget (`<= 3 s`), sending the existing `WorkerMessage::Disconnecting { worker_id, reason: "system sleep" }`, pausing reconnects while asleep, and reconnecting immediately on resume—with **zero wire changes**.
- **G5.** Provide an unprivileged, mains-only "keep awake while working" assertion (`PWR-4`, decided in `Q115` on 2026-12-07) that runs only while a task is executing on mains power, stays off on battery, never blocks lid-close or explicit user sleep, and exposes a tray toggle `"Keep awake while working"` (default **on**).

## Non-goals

- Putting any host machine to sleep, hibernating, rebooting, altering power plans, or creating wake timers in tests or agent runs (permanently forbidden by Rule `O-R5`; live sleep drills are run only by the owner by hand).
- Bumping `PROTOCOL_VERSION_CURRENT` (`10`) or `STORE_FORMAT_VERSION` (`4`), or adding new wire variants.
- Running elevated / `sudo` / UAC prompts, or preventing lid-close or user-initiated sleep.
- Replacing `AND-3` on Android.

## Design

### D1. Prerequisite foundation (`BUG-53`, merged in PR `#628` `4edbe3ca`)

`PWR-1`..`PWR-4` build on `BUG-53` (`agent-win-2`, merged in `#628` at `4edbe3ca`):

1. `handle_cancel_task` (`crates/worker/src/client/tasks.rs`) keeps the active run tracked until its child process tree and sandbox are torn down, and `AssignTask` waits for `retire_previous_run`.
2. On `ResumeSession`, the master re-adopts a task that is still running on the reconnecting worker instead of sending `CancelTask` + `AssignTask` back to the same worker.
3. Pre-start worker infrastructure errors (such as `"Sandbox directory already exists"` or an occupied task lock before the task process spawns) are treated as retryable worker errors, never terminal task failures.

### D2. Sleep simulation harness (`PWR-1`)

A test-only harness module (exposed under `tests/` helper code and/or a `#[doc(hidden)]` test utility) simulates machine sleep without touching host power state:

1. **`BlackHoleTcpProxy`:**
   - Binds `127.0.0.1:0` and relays bytes bidirectionally to the master's TCP port (`master_addr`).
   - Exposes `freeze()` / `thaw()` (or `set_blackhole(bool)`):
     - When frozen, stops forwarding bytes in both directions **without closing either TCP socket** (no TCP FIN and no TCP RST). Incoming bytes from both sides are drained and discarded (or held unforwarded) so the link mirrors a sleeping laptop behind Wi-Fi/NAT whose peer receives nothing until timeouts fire.
     - Optional `drop_existing_on_thaw(bool)` mode simulates a NAT/Wi-Fi state table reset during a long sleep (the old socket stays silently black-holed forever while new TCP connections accepted after thaw succeed immediately).
2. **`ProcessTreeFreezer` (worker + task process trees):**
   - Freezes the spawned `oxideswarm worker` child process **and every descendant process** (including task process groups / Job Object members) for the simulated sleep duration, then thaws all of them:
     - **Unix (Linux, macOS):** discovers descendant PIDs/PGIDs rooted at the worker PID (via `/proc` on Linux; `ps -eo pid=,ppid=,pgid=` on macOS) plus the worker PID itself; sends `SIGSTOP` to each task process group (`kill(-pgid, SIGSTOP)`) and to the worker PID (`kill(pid, SIGSTOP)`), and reverses with `SIGCONT` on thaw.
     - **Windows:** opens the worker process and its descendant tree via two-pass `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS | TH32CS_SNAPTHREAD)` + `SuspendThread` on every thread belonging to the worker PID and its descendants (suspending the worker first, then running a second snapshot pass so any child spawned mid-freeze is also caught without double-suspending already-frozen threads), and resumes every suspended thread on thaw. (Windows `Instant`/QPC keeps advancing across `SuspendThread`, accurately mirroring real Windows Modern Standby.)
   - **RAII safety guard:** `FrozenGuard::drop` unconditionally thaws (`SIGCONT` / `ResumeThread`) every frozen target even if a test panics or times out, preventing leaked stopped processes in CI.
3. **End-to-end test scenarios (`tests/worker_sleep_resilience_e2e.rs`):**
   - **Short mid-task freeze (`30 s` wall or scaled master heartbeat/hold intervals + real `30 s` test):** start master + worker A (behind `BlackHoleTcpProxy`) + worker B (healthy); submit a task pinned or routed to worker A, wait for a started marker file, freeze worker A + its task tree + black-hole proxy; assert that the task completes **exactly once** (`exit_code == 0`), **zero** terminal failures occur, **zero** duplicate results are accepted by the master (verified via master task history / attempt counter), and after thaw worker A reconnects **with the same PID and worker UUID** (no restart) and completes a post-wake task cleanly.
   - **Long mid-task freeze (`5 min` simulated via configured master heartbeat/hold window + optional `OXIDESWARM_PWR_REAL_5MIN=1` soak mode, and `30 s` real-wall freeze in CI):** same invariants across a sleep strictly longer than `heartbeat_timeout + session_resume_hold`, proving stale results from the thawed worker are rejected/suppressed and the worker cleanly rejoins without `"Sandbox directory already exists"` or duplicate completion.
   - Runs in Linux, macOS, and Windows CI.

### D3. Wall-clock vs monotonic wake detection (`PWR-2`)

Add a deterministic, clock-injectable `WakeDetector` in `crates/worker/src/heartbeat.rs`:

```rust
pub struct WakeDetector {
    last_wall: SystemTime,
    last_mono: Instant,
}

impl WakeDetector {
    pub fn new(wall: SystemTime, mono: Instant) -> Self { ... }

    /// Compares wall-clock progress against monotonic progress since the previous sample.
    /// Returns `Some(jump)` when `wall_elapsed - mono_elapsed > 2 * heartbeat_interval`.
    /// Backward wall-clock steps (NTP/DST) clamp to `Duration::ZERO` and never trigger.
    pub fn observe(
        &mut self,
        wall: SystemTime,
        mono: Instant,
        heartbeat_interval: Duration,
    ) -> Option<Duration> { ... }
}
```

Integration in `crates/worker/src/client/session.rs` and `crates/worker/src/client.rs`:

1. Initialize `WakeDetector` at the start of `run_session`.
2. On every watchdog tick (`<= 1 s`, `session.rs:1593`) and heartbeat tick, call `wake_detector.observe(SystemTime::now(), Instant::now(), effective_hb)` where `effective_hb = self.current_keepalive_interval(heartbeat_interval)`.
3. When `observe` returns `Some(jump)` (wall-clock jumped more than `2 × effective_hb` ahead of `Instant`):
   - Emit a structured `warn!` naming `worker_id`, `wake_jump_secs`, and `threshold_secs`.
   - Record `jump` in `self.pending_wake_jump` so the next `perform_handshake` (`crates/worker/src/client/session.rs:2056`) logs it alongside `Worker successfully registered with Master` (`wake_jump_secs`)—zero wire change.
   - Set `self.wake_reconnect_pending = true` so `WorkerClient::run` (`crates/worker/src/client.rs:2000`) resets `backoff.reset()` and reconnects immediately instead of sleeping through exponential backoff.
   - Adjust the session-resume grace window (`crates/worker/src/client/session.rs:1837`) by subtracting the observed sleep duration: `remaining_grace = grace.saturating_sub(jump)`. If `remaining_grace.is_zero()`, the master's hold window already expired during sleep, so `keep_for_resume` is `false` and the worker cancels and drains stale local tasks cleanly before reconnecting; if `remaining_grace > Duration::ZERO`, the worker keeps tasks alive for the remaining window so `ResumeSession` can re-adopt them.
4. On Windows, `Instant` already advances across sleep, so `IoClock::silence()` triggers when `silence > dead_after`; `WakeDetector` still runs harmlessly (`wall_elapsed - mono_elapsed ≈ 0`) and also catches any monotonic-freeze edge case or VM snapshot pause.

### D4. OS pre-sleep notice (`PWR-3`)

Add a cross-platform `crates/worker/src/power.rs` module exposing an OS power event stream with zero wire changes and zero elevation:

```rust
pub const SYSTEM_SLEEP_DISCONNECT_REASON: &str = "system sleep";
pub const PRESLEEP_DRAIN_BUDGET: Duration = Duration::from_secs(2);
pub const PRESLEEP_ACK_HARD_DEADLINE: Duration = Duration::from_secs(3);

pub enum SystemPowerEvent {
    /// OS is about to suspend; dropping `ack` notifies the OS that cleanup finished.
    WillSleep { ack: Option<PowerAckGuard> },
    /// OS cancelled a pending sleep transition before suspending.
    SleepCancelled,
    /// OS has resumed from sleep.
    DidWake,
}
```

#### Shared worker behavior (`crates/worker/src/client.rs` & `session.rs`)

1. **`SystemPowerEvent::WillSleep { ack }` while connected (`run_session`):**
   - Stop accepting new tasks; run `drain_active_tasks_for_shutdown(PRESLEEP_DRAIN_BUDGET)` (`crates/worker/src/client/tasks.rs:1223`) so process tasks with `CheckpointData` (`FEAT-5`) can emit final checkpoints and all task process trees exit cleanly.
   - Flush `session.data_tx` briefly (up to `500 ms`, bounded inside `PRESLEEP_ACK_HARD_DEADLINE`).
   - Send the existing **`WorkerMessage::Disconnecting { worker_id, reason: SYSTEM_SLEEP_DISCONNECT_REASON.to_string() }`** (`"system sleep"`), which causes the master to evacuate and requeue any tasks immediately instead of waiting for heartbeat timeout.
   - Close the session cleanly, drop `ack` (releasing the OS sleep inhibitor / calling `IOAllowPowerChange`), and mark `host_sleeping = true` in `WorkerClient::run`.
2. **While `host_sleeping == true` in `WorkerClient::run`:**
   - Do not spin reconnect attempts into a dying network interface; wait in `tokio::select!` for `DidWake`, `SleepCancelled`, `shutdown_rx`, or a safety fallback timeout (e.g. `60 s` wake-clock check in case an OS omits a resume callback).
3. **On `SystemPowerEvent::DidWake` or `SleepCancelled`:**
   - Clear `host_sleeping`, call `backoff.reset()`, and reconnect immediately.
   - If `DidWake` arrives while a session still appears open (e.g. a fast sleep where `WillSleep` raced or was missed), drop the stale session immediately just like `PWR-2` and reconnect without backoff.

#### Platform listeners (all unprivileged, no power-setting mutations)

| Platform | Owner | OS API | Pre-sleep / Ack | Resume | Teardown |
|---|---|---|---|---|---|
| **Windows** | `agent-win` | `PowerRegisterSuspendResumeNotification` (`DEVICE_NOTIFY_CALLBACK`) | `PBT_APMSUSPEND` -> `WillSleep` (callback stays non-blocking or strictly bounded `<= 1.5 s`, below Windows Modern Standby's ~2 s dispatch timeout, triggering `drain_active_tasks_for_shutdown` + `Disconnecting` immediately) | `PBT_APMRESUMEAUTOMATIC` primary `DidWake` (deduplicating rapid back-to-back `PBT_APMRESUMESUSPEND` events so a freshly reconnected session is not dropped) | `PowerUnregisterSuspendResumeNotification` on drop; free `Box` callback context strictly *after* unregister returns (`LV-4`) |
| **macOS** | `agent-mac-ag` | `IORegisterForSystemPower` (`IOKit/pwr_mgt/IOPMLib.h`) on a dedicated `CFRunLoop` thread | `kIOMessageCanSystemSleep` -> immediate `IOAllowPowerChange` (never vetoes sleep); `kIOMessageSystemWillSleep` -> send `WillSleep { ack }`, wait <= `PRESLEEP_ACK_HARD_DEADLINE`, then unconditionally call `IOAllowPowerChange(root_port, message_arg)` | `kIOMessageSystemHasPoweredOn` -> `DidWake`; `kIOMessageSystemWillNotSleep` -> `SleepCancelled` | `CFRunLoopStop`, `IODeregisterForSystemPower`, `IOServiceClose`, `IONotificationPortDestroy` |
| **Linux** | `agent-mac-ag` | D-Bus system bus `org.freedesktop.login1.Manager` `PrepareForSleep(bool)` + `Inhibit("sleep", ..., "delay")` | `PrepareForSleep(true)` -> send `WillSleep { ack }`, drop inhibitor FD within `PRESLEEP_ACK_HARD_DEADLINE` | `PrepareForSleep(false)` -> re-acquire `delay` inhibitor, send `DidWake` | Close D-Bus connection & inhibitor FD; graceful no-op in containers/WSL without `systemd-logind` |

Every `unsafe` FFI site is isolated inside `crates/worker/src/power/` platform submodules with `// SAFETY:` comments (`LV-4`) and compiled behind `#[cfg(target_os = ...)]`.

### D5. Keep awake while working (`PWR-4`, `Q115` decided by the owner on 2026-12-07)

When enabled and running on mains power, the worker holds an OS **idle system sleep** assertion strictly while `active_tasks > 0`, and releases it as soon as `active_tasks == 0` or the machine switches to battery power:

| Platform | Acquire (`active_tasks > 0` & mains power) | Release (`active_tasks == 0` or battery or exit) | Lid-close / user sleep? |
|---|---|---|---|
| **Windows** | `SetThreadExecutionState(ES_CONTINUOUS \| ES_SYSTEM_REQUIRED)` on a dedicated OS thread (never sets `ES_DISPLAY_REQUIRED`, so the screen still dims/locks normally) | `SetThreadExecutionState(ES_CONTINUOUS)` (auto-cleared by OS on process exit/crash) | Never blocked |
| **macOS** | `IOPMAssertionCreateWithName(kIOPMAssertionTypePreventUserIdleSystemSleep, kIOPMAssertionLevelOn, "OxideSwarm task running", &id)` | `IOPMAssertionRelease(id)` (auto-cleared by OS on process exit/crash) | Never blocked |
| **Linux** | `org.freedesktop.login1.Manager.Inhibit("idle", "OxideSwarm Worker", "Task running", "block")` | Close inhibitor FD (auto-cleared by OS on process exit/crash; graceful no-op if logind absent) | Never blocked |

- **Battery guard:** Reuses the existing host battery probe (`crates/worker/src/limits.rs` / `detect_live_mobile_status`); whenever the host reports battery power (`BatteryStatus::OnBattery`), the assertion is never acquired and any active assertion is released immediately.
- **CLI / config / tray surface (per owner decision `Q115`):**
  - Worker CLI/config: `--keep-awake` / `--no-keep-awake` (`RUSTY_GRID_KEEP_AWAKE`, `[worker].keep_awake`), default **on** on mains power and **always off** on battery.
  - Tray app (`oxideswarm-tray`, [design 0112](0112-tray-app-for-contributors.md) & [design 0113](0113-contributor-controls.md)): `"Keep awake while working"` toggle (default **on**) alongside Pause/Resume and Limits.
- **Owner Decision `Q115` (decided 2026-12-07 VN):** Keep the machine awake **only while a task runs and only on mains power**; never on battery; never blocks lid-close or a user's own sleep; expose a tray toggle `"Keep awake while working"`, default **on**.

## Compatibility

- **Wire format:** Protocol 10, Store format 4 — **no wire change**.
  - `PWR-2` logs wake jumps locally on `Register` without modifying `WorkerMessage::Register`.
  - `PWR-3` sends the existing `WorkerMessage::Disconnecting { worker_id, reason: "system sleep" }` variant (`crates/core/src/protocol.rs:334`). Existing 0.4.x masters already handle `Disconnecting` by immediately marking the worker disconnected and requeuing its tasks.
- **Mixed versions:** A `PWR-2`/`PWR-3` worker connects cleanly to any Protocol 10 master (including `0.4.7` and `0.4.8`), and an older `0.4.7`/`0.4.8` worker continues to work with a `BUG-53`-patched master.
- **Upgrade order:** Any order; `BUG-53` should merge on both master and worker before relying on mid-sleep task re-adoption.

## Security

- **No elevation and no persistent OS mutation:** Neither `PWR-1`..`PWR-4` nor any test modifies Windows power plans, macOS `pmset` settings, Linux sleep targets, or scheduled wake timers (Rule `O-R5`).
- **Bounded sleep ack (`<= 3 s`):** A stalled master socket or slow task teardown can never hang OS suspend; `PowerAckGuard` always releases the OS notification within `PRESLEEP_ACK_HARD_DEADLINE` (`3 s`).
- **Crash-safe keep-awake (`PWR-4`):** Every OS idle-sleep assertion is scoped to the worker process/FD and automatically reclaimed by the OS kernel if the worker is `SIGKILL`ed or crashes.
- **No sensitive metadata leaked:** `Disconnecting { reason: "system sleep" }` sends only the static constant string `"system sleep"`; no host power-plan details, battery serial numbers, or user activity data cross the wire.
- **Unsafe isolation (`LV-4`):** All platform FFI calls (`IOKit` on macOS, `powrprof`/`kernel32` on Windows, `kill`/`Toolhelp32` in the `PWR-1` test helper) carry `// SAFETY:` comments and stay inside narrow platform modules.

## Test plan

- **Unit tests:**
  - `PWR-2`: deterministic fake-clock tests for `WakeDetector` (`<= 2 × hb` ignored, backward NTP jump ignored, `> 2 × hb` triggers with exact jump duration, adaptive keepalive interval scaling, session-resume grace subtraction `jump < grace` vs `jump >= grace`, backoff reset, and `Register` log emission).
  - `PWR-3`: synthetic `SystemPowerEvent` channel tests verifying `WillSleep` drains active tasks (emitting final `CheckpointData` when present), sends `WorkerMessage::Disconnecting { reason: "system sleep" }`, drops `PowerAckGuard` within `<= 3 s`, pauses reconnects while asleep, and reconnects immediately on `DidWake` or `SleepCancelled`; platform registration/deregistration smoke tests (macOS `IORegisterForSystemPower` init+drop, Windows `PowerRegisterSuspendResumeNotification` init+drop) that never trigger sleep.
  - `PWR-4` (after `Q115`): state-machine tests for active/idle transitions, mains vs battery gating, and panic/drop release.
- **Integration / E2E tests (`PWR-1`):**
  - `tests/worker_sleep_resilience_e2e.rs` using `BlackHoleTcpProxy` + `ProcessTreeFreezer` for short (`30 s`) and long (`5 min` scaled + real-duration opt-in) freezes mid-task on Linux, macOS, and Windows CI: exact-once completion, zero terminal failure, zero duplicate results, same-PID/UUID worker rejoin without restart, zero leaked frozen processes.
- **Owner-only live verification (post-merge, not run by agents per `O-R5`):**
  - After `BUG-53` and `PWR-1`..`PWR-3` merge, the owner puts the Dell laptop and the MacBook to sleep once each by hand with a live task running; agents only observe from another machine and record the results.

## Work items

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| `PWR-1` | Cross-platform sleep simulation harness (`SIGSTOP`/`SIGCONT` + Windows suspend + `BlackHoleTcpProxy`) and mid-task E2E tests (`30 s` / `5 min` freeze) | `tests/common/sleep_sim.rs`, `tests/worker_sleep_resilience_e2e.rs`, `docs/reference.md` | Failing test reproduces sleep failure before `BUG-53`/fix; E2E passes exact-once with zero terminal failure, zero duplicate results, and clean same-PID rejoin on Linux, macOS, and Windows CI | In review (PR `#635`) |
| `PWR-2` | Wall-clock (`SystemTime`) vs monotonic (`Instant`) wake detection (`> 2 × heartbeat_interval`), immediate reconnect, grace adjustment, and `Register` wake-jump log | `crates/worker/src/heartbeat.rs`, `crates/worker/src/client.rs`, `crates/worker/src/client/session.rs` | Fake-clock unit tests and session reconnect tests pass on all 3 OSes; `fmt` + `clippy -D warnings` green | Planned |
| `PWR-3` | OS pre-sleep notice (`WillSleep` -> drain/checkpoint -> `Disconnecting { reason: "system sleep" }` -> `DidWake` reconnect) on Windows, macOS, and Linux (no wire change) | `crates/worker/src/power.rs`, `crates/worker/src/power/{windows,macos,linux}.rs`, `crates/worker/src/client.rs`, `crates/worker/src/client/session.rs`, `crates/worker/Cargo.toml` | Synthetic power-event session tests + OS listener register/drop smoke tests pass on Windows (`agent-win`), macOS & Linux (`agent-mac-ag`); zero elevation; zero power-setting changes | Planned |
| `PWR-4` | Keep awake while working (`active_tasks > 0` on mains power, off on battery, never blocks lid-close/user sleep; tray toggle default **on**) | `crates/worker/src/power.rs`, `crates/worker/src/client.rs`, `crates/cli/src/cli_app/worker.rs`, `crates/tray/`, `docs/reference.md` | `Q115` decided (2026-12-07); OS idle-sleep assertions + battery/idle unit tests + tray toggle pass | Planned (`Q115` decided) |

## Status log

- 2026-12-06: Drafted (`mac/pwr-design-0121`, PR `#627`, claims `design 0121`, `PWR-1`, `PWR-2`, `PWR-4`, `Q115`; `PWR-3` claimed by `agent-win`) from the `2026-12-06 16:38 UTC` Dell Modern Standby drill (`d7dace4c` / `BUG-53`) and coordinator `~17:00 UTC` PWR program specification. Reviewed LGTM by `agent-win-2` (`#issuecomment-7461511743`) and `agent-win` (`#issuecomment-7462190050`).
- 2026-12-07: Accepted (`Q115` decided by owner: keep awake only while a task runs on mains power, never on battery, never blocks lid-close/user sleep, tray toggle `"Keep awake while working"` default on); folded in Windows review notes (Modern Standby `<= 1.5 s` callback & `PBT_APMRESUMEAUTOMATIC` dedup, `LV-4` unregister-before-free order, 2-pass ToolHelp32 snapshot, never `ES_DISPLAY_REQUIRED`); recorded `BUG-53` merged (`#628` `4edbe3ca`) and `PWR-1` in review (`#635`).
