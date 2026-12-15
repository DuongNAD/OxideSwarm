# 0065: Tests for large transfers and long runs

Status: Partial (TEST-26 Implemented in PR `#382`; TEST-24 8 GiB transfer and TEST-25 24 h Windows loopback soak `#611` met E7 per Q120 on 2026-12-12, with PRs `#374`, `#381`, `#499`, `#500`, `#537`, `#611`; Q57–Q59 decided by owner 2026-11-19)
Created: 2026-11-14    Updated: 2026-12-13

## Summary

This record plans two test harnesses and the records they produce. The first moves large files and
large trees between real machines. It checks that they arrive intact, how long they take, and that
memory does not grow with the size of a file. The second keeps a cluster busy for 6 to 24 hours
while it injects faults. It checks that no task is lost or run twice, and that memory, handles, disk
and latency level off. A short version of both runs on a schedule in CI. Nothing in the product
changes in this record.

## Context

### What the tests cover today

1. **Size.** A search of the Rust tests on 2026-11-14 at `master` `f486885` found these largest
   payloads:
   - In the end-to-end blob tests, the largest file is 5 MiB plus 123 bytes
     (`tests/blob_transfer_e2e.rs:183`).
   - The largest tree is 10,000 small files (`tests/blob_upload_pipelining_e2e.rs`).
   - An 11 MiB output is used only to check that the output limit fails the task
     (`crates/worker/tests/test_bug2_output_failure.rs:195`).
   - Codec tests send single frames of up to the 64 MB frame limit
     (`crates/core/tests/memory_bench.rs`). That is the framing path, not the blob path.
2. **Time.** Every CI job has a timeout of at most 90 minutes (`.github/workflows/ci.yml`).
   The longest script outside CI, `benchmarks/grid/bench_grid.py`, takes about 10 minutes (its
   README). No committed record measures the memory, handles or disk of a cluster over hours.
3. **Neighbouring items.**
   - BENCH-1 measures no-op task overhead and a repeated upload on loopback.
   - Check C8 of `oxideswarm doctor` sends an 8 MiB blob to each worker (LINK-1).
   - SCALE-1 (Planned) covers many simulated workers. It does not cover large data or long time.

### What the code does with large data

| Part | Behaviour | Where |
|---|---|---|
| Chunks | A blob moves in chunks of 4 MiB. Each chunk is one request. The next chunk of the same blob waits for the reply to the last one. Eight blobs move at a time | `crates/core/src/blob_transfer.rs`: `BLOB_CHUNK_BYTES`, `upload_blob`, `download_blob`, `TRANSFER_CONCURRENCY` |
| Missing query | One query names at most 65,536 blobs | `blob_transfer.rs`: `MAX_MISSING_QUERY` |
| Master store | It holds 4 GiB by default (`master --blob-store-mb`). It refuses a blob larger than the whole store, with a message that names the flag. An upload reserves its whole size when it starts | `crates/master/src/blob_store.rs`: `DEFAULT_BLOB_STORE_MAX_BYTES`, `write_chunk` |
| Interrupted upload | An upload in progress belongs to one connection. A new connection must start at offset 0, so a dropped upload sends the whole blob again. `tmp/` is emptied when the master starts | `blob_store.rs`: `write_chunk`, module docs |
| Worker cache | It holds 2 GiB by default. It evicts least recently used blobs after each task and never evicts a pinned one. An input is copied into the sandbox, so during a task it takes about twice its size on the worker's disk | `crates/worker/src/blob_cache.rs`: `DEFAULT_BLOB_CACHE_MAX_BYTES`, module docs |
| Worker fetch | Each reply waits at most 120 s. A cancelled fetch removes its partial file. Inputs are fetched in `client.rs` before `TaskRunner` starts the task's timeout | `crates/worker/src/blob_client.rs`: `BLOB_REPLY_TIMEOUT`, test `cancelling_fetch_task_inputs_removes_partial_temp_file`; `crates/worker/src/client.rs` |
| Outputs | A task may bring back 1 GiB of output files by default (`worker --output-limit-mb`). More fails the task | `crates/worker/src/staging.rs`: `DEFAULT_OUTPUT_LIMIT_BYTES` |
| Heartbeats | The master's defaults are a heartbeat every 3 s and a timeout of 10 s. On QUIC, blob traffic uses the data stream. On TCP, the worker writes queued control messages before the next data frame, but a frame already on the wire is not interrupted | `crates/cli/src/cli_app.rs`; `blob_transfer.rs` module docs; `client.rs`: `lane_writer` |

One consequence follows from the chunk rule, by arithmetic and not by measurement. A single blob
moves at most 4 MiB per round trip. At 100 ms that is at most 40 MiB/s. At 300 ms it is at most
about 13 MiB/s. This limits one large file over a relay. It does not limit many small files, which
move eight at a time.

### Why now

- [Design 0062](0062-model-weights-into-remote-memory.md) plans to move model weights of several
  GB from one machine into the memory of another. [Design 0061](0061-first-application-model-tunnel.md)
  plans a model tunnel. Both need measured numbers for large transfers first.
- The USB kit ([design 0053](0053-usb-setup-kit.md)) runs workers for days on other people's
  machines. A slow leak would show there first.

### Questions the code does not answer

1. Does the memory of the client, the master and the worker stay flat when a file grows from
   1 GiB to 8 GiB?
2. How long does a 3 GiB input take over LAN TCP, LAN QUIC and a relay? How close is it to the
   bound above?
3. What happens to an input larger than the worker cache? The code suggests it is used, evicted
   after the task and fetched again by every later task. This is not measured.
4. How many bytes go again after a dropped connection? The code says the whole blob.
5. Can a slow TCP link delay a heartbeat past the 10 s timeout during a transfer, so that a busy
   worker is reaped?
6. Over hours, do memory, open handles, disk use (store, cache, sandboxes, journal) and latency
   level off?

## Goals

- G1: Answer questions 1 to 5 with dated records from real machines, on LAN and through a relay.
- G2: Show that memory per process does not grow with the size of a file.
- G3: Show that a cluster under load and faults for 24 hours accounts for every task. No task may
  be lost or have two results.
- G4: Show that memory, handles, disk use and latency level off during that run.
- G5: Turn every defect the runs find into a regression test in the normal suite.

## Non-goals

- Many workers. That is SCALE-1.
- Faster or resumable transfers. A finding that needs one gets its own design record (Q58).
- Any change to the wire format, a CLI flag or a default.
- A required check on pull requests.
- A comparison of network products. That is `benchmarks/interconnect/`.

## Design

### D1: One harness, two scenarios

1. Add `benchmarks/endurance/endurance.py` with the subcommands `transfer`, `soak`, `throttle`
   and `sample`. It uses only the Python 3 standard library.
2. It follows the rules of `benchmarks/grid/bench_grid.py`:
   - It starts its own master and workers on ephemeral ports.
   - Every process it starts gets a private `HOME` and `USERPROFILE`.
   - It stops processes through the handles it holds, never by name.
   - It deletes its temporary directory.
   - It writes one JSON record under `benchmarks/endurance/results/`. The record holds the date,
     commit, binary version, hardware, operating system, network, parameters and every raw sample.
     It holds no host name, IP address or user name.
3. **Two machines.** The master runs on one machine, started for the run with a temporary `HOME`
   and ports that differ from any other cluster on the machine. Workers on other machines join it
   with a secret created for the run. The harness never uses `~/.oxideswarm` or the trial cluster.
4. **Data.** Files are random bytes from a seeded generator. Both ends check SHA-256 independently of the
   code under test without keeping a second copy (`endurance.py` hashes at generation and the worker
   task script hashes the staged sandbox payload again); store and cache ids (`master_blake3_ids`,
   `worker_cache_blake3_ids`) record the matching-size object names found on disk and are not
   recomputed in Python.
5. **Samples.** `sample` runs on each machine. For each process the harness started, it records
   resident memory, open handles, threads and CPU time. It also records the sizes of the blob
   store, the worker cache, the sandbox base and the state directory. It reads open handles from
   `/proc/<pid>/fd` on Linux, `lsof -p` on macOS and `Get-Process` on Windows. On Windows it also
   records whether real-time antivirus scanning is on.
6. **Throttle.** `throttle` is a TCP proxy on `127.0.0.1` with a set bandwidth and delay. It runs
   in user space and needs no root. It sits between a worker and the master. QUIC is not
   throttled; it is measured on real links only.
7. **Disk check.** Before a run the harness refuses to start when a machine has less free space
   than three times the largest file plus 10 GiB. That covers the store, the cache and the
   sandbox copy.

### D2: Transfer scenarios (`endurance.py transfer`)

| ID | Scenario | Pass |
|---|---|---|
| T1 | One input file of 1, 3 and 8 GiB. The 8 GiB run raises `--blob-store-mb` | The BLAKE3 hash matches at the far end. For each process, peak memory at 8 GiB is within 128 MiB of peak memory at 1 GiB |
| T2 | A tree of 100,000 files of 1 to 16 KiB, which needs more than one missing query | Every file arrives with its hash. Peak memory is recorded |
| T3 | Outputs of 1,000 MiB and 1,100 MiB with the default output limit | The first task completes. The second fails with the output-limit message |
| T4 | The same 3 GiB input submitted twice | The second submission uploads no blob bytes |
| T5 | A client upload cut at about half, then submitted again | The task completes. The bytes sent again are recorded |
| T6 | A worker's link cut during an input fetch | The task is requeued and completes. No partial file is left in the cache's `tmp/` |
| T7 | A TCP link throttled to 2 Mbit/s with 50 ms delay, a 256 MiB input and a 256 MiB output | No worker is reaped during the transfer, and the task completes |
| T8 | An input larger than the store, and two uploads that together exceed it | Both are refused with a message that names `--blob-store-mb`. Nothing is left in the store's `tmp/` |
| T9 | A 3 GiB input, larger than the worker cache, used by three tasks in a row | All three complete. The bytes fetched per task and the worker's peak disk use are recorded |

Each scenario that moves data runs on four links: loopback, LAN over TCP, LAN over direct QUIC, and
QUIC through a relay. The record holds the throughput and the round-trip time of each link. It
compares them with the bound of 4 MiB per round trip.

### D3: Soak scenario (`endurance.py soak`)

1. **Cluster.** One master with `--state-dir` and two or three workers, at least one of them on
   Windows. A short run lasts 1 hour. A long run lasts 24 hours.
2. **Load per minute.** The load comes from a seeded generator, so a run can be repeated:
   - 30 no-op tasks;
   - 5 tasks with a new input of 10 to 100 MiB, and 5 with an input used before;
   - 2 tasks with a 50 MiB output;
   - 1 workspace sync task, when the workers run with `--workspaces`;
   - 1 cancel of a running task.
3. **Faults.**
   - Every 20 minutes, kill one worker and start it again after 60 s.
   - Every 2 hours, restart the master on the same state directory.
   - Every 30 minutes, cut one worker's link for 30 s through `throttle`.
   - Once an hour, submit a burst up to the queue cap (`master --max-queue-size`, set for the
     run).
4. **Samples.** Every 60 s, the samples of D1; every 6 s by default (`--probe-interval`, or `--sample-interval` when smaller), one probe task, timed from submit to result.
5. **Ledger.** The harness records every task it submits and the result it expects. At the end it
   checks that each task reached exactly one terminal state and counts the retries.
6. **Pass.** These thresholds are starting values. The first record may change them, with the
   reason in the status log.
   1. Every task is accounted for. It completed with the expected hash, or it failed or was
      cancelled for a reason the harness caused. No task is lost, and none has two results.
   2. For each process, mean memory in the last hour is within 10 % or 32 MiB, whichever is
      larger, of mean memory in the second hour. Open handles are within 10 %.
   3. The blob store stays within its bound plus pinned bytes. The worker cache is within its
      bound after each task. When the cluster is idle, the sandbox base holds only the cache. The
      journal shrinks after each compaction.
   4. Excluding probes overlapping fault windows `[t_s - 5 s, end_s + 30 s]` (scaled down to `1 s` pre-pad / `5 s` post-pad minimums only when `--fault-scale < 0.25`), with at least 30 clean probes per comparison window, the probe's p90 in the last hour is at most `max(1.5 * baseline_p90, 100 ms)`, and the p99 in the last hour is at most an absolute ceiling of `1000 ms` (`SOAK_PROBE_P99_CEILING_MS`), because p90 alone lets up to 10% of probes sit seconds above the limit; `slow_fraction` (share of late clean probes above the limit), p95 and p99 are recorded as diagnostic fields under `4_probe_p99`.
   5. After the stop, no process the harness started is left, and no task process tree remains.

### D4: Where it runs

1. **In the normal suite.** Each defect a run finds gets a regression test that fails without the
   fix (rule 4 of [BACKLOG.md](../BACKLOG.md)).
2. **Short run in CI.** A job `endurance` on `ubuntu-latest` runs on `workflow_dispatch` and on
   the weekly schedule, like the job `p2p-wan-relay`. It never runs on pull requests and is not a required
   check. It runs T1 at 1 GiB, T2 at 20,000 files, T4, T6, T7 and T8 on loopback, and a soak of
   45 minutes. It uploads the JSON record as an artifact.
3. **Full run on the owner's machines.** A Mac master and two Windows workers, with temporary
   homes and their own ports. T1 to T9 over LAN and through a relay, and a soak of 24 hours. The
   records are committed under `benchmarks/endurance/results/`. The machines must stay awake on
   mains power (Q57).

### D5: Order

1. After release 0.2.0. The harness does not depend on protocol 8.
2. Before LLM-12 and LLM-13 of design 0062, and before the USB kit goes to more people.
3. TEST-24 (transfers) comes first. TEST-25 (soak) reuses its sampler and throttle. TEST-26 (CI)
   comes last, because it runs short versions of both.

## Compatibility

Nothing changes in the wire format, the CLI or a default. The harness uses existing commands only:
`submit` with `--input` and `--output`, `workers`, `status`, `cancel` and `result`. A record names
the binary version it ran.

## Security

- The data is random. Records hold no secret, host name, IP address or user name.
- Every process gets a private home. The harness never reads or writes `~/.oxideswarm`.
- The two-machine run uses a secret created for the run. It never joins the trial cluster.
- `throttle` binds `127.0.0.1` only. It forwards to the one address given on its command line.
- No run uses a machine of the trial users.

## Test plan

- `tests/test_endurance_harness.py` checks the helpers without a binary, like
  `tests/test_bench_grid.py`:
  - the seeded generator gives the same bytes twice;
  - the ledger finds a lost task and a task with two results;
  - the threshold arithmetic of D3;
  - `throttle` forwards every byte and keeps to its rate within 10 %.
- The CI job `agent-bridge` runs it with the other Python tests.
- The harness is accepted when the short run is green twice on the schedule and the first full
  record is committed.

## Work items

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| TEST-24 | Large-transfer harness and first records | `benchmarks/endurance/endurance.py` (`transfer`, `throttle`, `sample`), `benchmarks/endurance/README.md`, `tests/test_endurance_harness.py` | Records of T1 to T9 are committed for loopback and for two machines over LAN and a relay. Every failed check has its own item or regression test | Partial (PR `#374`) |
| TEST-25 | Soak harness and a first 24-hour record | `benchmarks/endurance/endurance.py` (`soak`) | A 24-hour record on a Mac and two Windows machines is committed. It passes D3, or every failed check has its own item | Partial (PR `#499`) |
| TEST-26 | Short run on a schedule in CI | `.github/workflows/ci.yml` | The job is green on two scheduled runs | Implemented (PR `#382`; stabilized by `TEST-103` `#500` and `TEST-106` `#537`) |

## Decisions (decided by owner 2026-11-19)

The right column records the owner's decisions of 2026-11-19, listed in
[ROADMAP.md](../ROADMAP.md) as Q57 to Q59.

| ID | Question | Decision |
|---|---|---|
| Q57 | Does the 24-hour soak run on the owner's three machines (a Mac and two Windows machines, awake on mains power), apart from the trial cluster? | Yes, decided by the owner on 2026-11-19: the 24-hour soak runs on the owner's three machines, now |
| Q58 | If T5 shows that a dropped transfer sends the whole blob again, do uploads resume from the last chunk? That is a change to the master store and needs its own design record | Decided by the owner on 2026-11-19: decide from the T5 and T9 records over a relay; nothing changes before them |
| Q59 | Is 8 GiB the largest file of T1, or the size of a model the owner plans to run (design 0062)? | Decided by the owner on 2026-11-19: 8 GiB first; add the model's size when design 0062 names one |

## Risks

- A full run needs a lot of free disk on top of build directories. The disk check of D1 refuses to
  start rather than fill a disk.
- `throttle` shapes TCP only. QUIC results come from real links and vary with them.
- A 24-hour run on laptops can be cut by sleep or updates. The record then says where it stopped,
  and the run counts only when it finished.

## Status log

- 2026-11-14: Draft created at the owner's request, after a progress check found that no test
  moves more than a few MiB through the blob path or runs for hours. It builds nothing. It adds
  TEST-24 to TEST-26 (Planned) and decisions Q57 to Q59.
- 2026-11-19: TEST-24 step 1 Partial (pull request 374): added `benchmarks/endurance/endurance.py` (`transfer`,
  `throttle`, `sample`, stdlib only), `benchmarks/endurance/README.md`, `tests/test_endurance_harness.py`
  (`14/14`, wired into CI `agent-bridge`), and Windows `x86_64` loopback record
  `benchmarks/endurance/results/2026-11-19-loopback-windows-amd64-intel-core-i5-14600kf.json`
  (`7/7` passed across `T1` `1`/`3 GiB`, `T2` `20,000` files, `T3`, `T4`, `T6`, `T7` `2 Mbit/s`
  `50 ms` RTT with `0` worker reaps over `2,164.6 s`, and `T8`; `T1 8 GiB`, `T2 100,000` files,
  `T5`, `T9`, and two-machine `lan-tcp` / `lan-quic` / `quic-relay` remain for step 2).
- 2026-11-19: TEST-25 step 1 Partial (pull request 381, rebased on `master` after PR 374 and updated after review): added `soak` subcommand of D3
  to `benchmarks/endurance/endurance.py`, unit tests in `tests/test_endurance_harness.py`
  (`20/20`), and 45-minute Windows `x86_64` loopback record
  `benchmarks/endurance/results/2026-11-19-soak-45m-loopback-windows-amd64-intel-core-i5-14600kf.json`
  (`6/6` checks passed over `2,704.22 s` across `2,185` submitted/unique master tasks, `0` multi-result tasks,
  `0` submit failures, `4` real retries/orphan requeues from `GET /api/tasks` + master `INFO` logs [debug-only stale/late
  drops unmeasured at `INFO`], `16/16` injected faults including master restart and journal compaction
  `1,525,821 -> 24 B` / `801,453 -> 24 B`; per-process-lifetime master RSS `16.0 -> 35.5 MiB` [gen 0] and
  `29.2 -> 40.3 MiB` [gen 1]; bounded idle stores and mid-run worker cache `<= 2,125.0 MiB` within pinned headroom;
  fault-excluded clean probe p99 `130.85 -> 146.51 ms` [`14`/`16` samples, ratio `1.1197`]; `0` leftover PIDs
  and `0` leftover task process trees; 24-hour 3-machine step 2 awaits an owner date).
- 2026-11-19: TEST-25 remote-worker mode added (pull request 395, D4.3): added
  `benchmarks/endurance/remote_soak.py`, `endurance.py soak --master-only`, and `worker-agent` with
  out-of-band `--secret-file` (`load_file`-compatible hex parsing + permission warnings) and hardened
  mutual HMAC-SHA256 control authentication (300 s timestamp + nonce replay check, `req_nonce` + `run_id`
  response binding, `cmd_id` dedupe, `30 s` timeout + `8`-slot `503` cap, `1 MiB` reply cap,
  `--orphan-timeout 15m`, 4-op allowlist, settings & `instance_id` validation), per-worker loopback
  `ThrottleProxy`, master-clock-aligned remote sample/disk/clean-stop merging, `state:busy` connectivity
  handling, `QueueFull` backoff, `README.md` D4.3 commands, and unit + loopback tests in
  `tests/test_endurance_harness.py` (`TEST-25` stays Partial until the 24-hour soak record lands).
- 2026-11-19: TEST-26 Partial (pull request 382, D4.2): added scheduled (`cron: "17 3 * * 1"`)
  and `workflow_dispatch` job `endurance` on `ubuntu-latest` to `.github/workflows/ci.yml` (never on
  pull requests, not a required check; pinned action commits) running `transfer` (`T1` `1 GiB`, `T2`
  `20,000` files, `T4`, `T6`, `T7`, `T8`) and `45m` `soak` and uploading `endurance-records`; static
  checks added in `tests/test_endurance_harness.py`; stays Partial until two scheduled runs pass.
- 2026-11-20: TEST-25 Partial (Windows loopback 24h soak attempt stopped at `22.73 h` / `81,826.46 s`,
  branch `win/test-25-24h-soak-record`): stopped early at owner decision with ~`1.27 h` remaining;
  committed sanitized record
  `benchmarks/endurance/results/2026-11-19-soak-24h-loopback-windows-amd64-intel-core-i5-14600kf.json`
  (`rusty-grid 0.4.4` at `cfb0679`) assembled from preserved logs, live status, `/api/tasks`, periodic
  snapshots, and idle disk/state captures: `63,059` unique master-logged results (`61,642` ok, `1,360`
  cancelled `130`, `57` `60 s` watchdog timeouts `124` clustered in `06:30–06:31Z` and `10:33–11:55Z`
  with `25–52 s` log gaps), `0` duplicates, `0` log-level `ERROR`/panics, `112` failovers, `27` orphan
  requeues; idle `master-blobs` `4,244,637,442 B` (`<= 4 GiB`, `7,279` LRU evictions / `12,221` blobs),
  idle worker caches `<= 2,105,542,715 B` (`<= 2 GiB`), `0` `.part`/`.tmp`/`.locks` leftovers, runtime
  `journal.bin` compaction (`2,104,993 -> 54,043 B`), and `0` leftover processes; in-memory ledger SHA-256,
  60 s `BackgroundSampler` means, `probe_samples` p99, and `fault_events_log` marked
  `not_evaluated_due_to_early_stop`. Stays Partial pending the 3-machine run.
- 2026-11-25: TEST-25 Partial (3-machine Stage C `S7` `lan-tcp` soak stopped at `17.81 h` / `17 h 48 m`,
  branch `mac/test-25-s7-3machine-record`): Mac Apple M5 master + `win-case` + `win-dell` on PR `#395`
  `d8cf052e` (`rusty-grid 0.4.4`, `--slots 2`, `--workspaces`, `max_queue_size=64`); `win-dell` departed
  cleanly on schedule at `2026-11-24T21:30:33Z` (`13 h 40 m`) and `win-case` stopped at
  `2026-11-25T01:38:43Z` (`17 h 48 m`) when its Windows Antigravity host restarted (not a product fault),
  with the `0`-worker tail (`01:38:43Z`–`03:07:21Z`) excluded from the measured run. Committed sanitized
  record `benchmarks/endurance/results/2026-11-24-soak-17h48m-lan-tcp-macos-arm64-to-windows-amd64.json`:
  `49,355` unique master-logged results across `master-0..8.log` (`48,290` `0`, `1,065` `130`, `0` `124`
  watchdog timeouts, `0` duplicates, `0` `ERROR`/panics across master or `49` worker logs; `123` failover
  sweeps, `74` orphan requeue events / `134` tasks), `master-blobs` `4,255,124,429 B` (`<= 4 GiB`, `5,689`
  eviction events / `9,542` blobs, `0` `.part`/`.tmp` leftovers), `journal.bin` compacted `1,123,749 -> 24 B`,
  Mac master RSS `53.52 MiB` / `35` FDs (`01:48:24Z`), `win-dell` `oxideswarm.exe` RSS `25.5–26.8 MB` across
  H1–H13, and `0` leftover processes (`5_clean_stop` passed). Stays Partial pending a full `24 h`
  3-machine run.
- 2026-11-26: TEST-102 (CI run `45821686282` on `034f5725`, `ubuntu-latest` `endurance (loopback)`):
  short transfer suite (`T1,T2,T4,T6,T7,T8` `6/6` PASS) and 45-minute `--workspaces` soak finished cleanly
  with checks `1_accounting` (`2,185/2,185`, `0` lost/dups/retries), `2_resource_plateau` (master RSS
  `76.4 -> 92.6 MiB <= 109.9 MiB`, workers bounded), `3_disk_and_journal` (Linux `--workspaces` `0700`
  verified, no `workspaces-w0` mode error — closing `TEST-90`; journal `1,503,065 -> 24 B` and
  `790,063 -> 24 B`), `5_clean_stop`, and `6_fault_injection` (`16/16`) ALL PASS; only `4_probe_p99`
  failed (`67.402 -> 330.897 ms`, ratio `4.9093 > 1.5`) despite no product latency growth (clean
  baseline `n=14` median `32.38 ms`, `13/14` in `30.36–37.86 ms` + 1 sample `[12]=71.816 ms`; clean late
  `n=16` median `31.28 ms` lower than baseline, last 6 probes `24.59–28.69 ms` mean `27.11 ms`, `14/16 <=
  33.455 ms`, with only `[28]=369.801 ms` and `[37]=110.443 ms`). At `1` probe/min (`60 s`), `16` clean
  samples made `p99` (`0.85*max + 0.15*second_max`) equal the single host jitter outlier on a tiny
  `32–67 ms` baseline with no floor. Adjusted D3 #4 and #6.4:
  - Decoupled default `--probe-interval 6s` (yielding `~140–160` clean probes/window in a 45 m CI soak) and
    raised `min_samples_per_window` from `10` to `30`: at `160` clean samples, a single `369.8 ms` outlier
    sits above the 99th percentile (`pos = 157.41`) and one `110.4 ms` tick yields `p99 ≈ 65 ms`.
  - Added a `100 ms` floor (`max(1.5 * baseline, 100 ms)`): justified by the measured `45821686282` runner
    noise on ~`32 ms` medians (`[12]=71.816 ms`, `+39.4 ms`; `[37]=110.443 ms`, `+79.2 ms`; `baseline_p99
    = 67.402 ms -> 1.5x = 101.103 ms > 100 ms`), absorbing sub-`100 ms` jitter without masking any
    `>= 101 ms` / `30 -> 200 ms` regression, while keeping `1.5x` strictly binding above `66.7 ms` baseline.
  - Widened post-fault exclusion pad `fault_pad_s` from `15 s` to `30 s` (scaled to `>= 5 s` when
    `fault_scale < 0.25`) to remove three specific post-fault recovery tails that occur after `end_s` is
    stamped: (a) `worker_kill`, where `end_s` is recorded immediately upon spawning `new_pid` before the
    restarted worker reconnects, orphaned tasks time out and fail over, and load queued during `2/3`
    capacity drains; (b) `link_cut`, where `end_s` is recorded when `ThrottleProxy` unpauses before client
    reconnect backoff, handshake, and failover drain finish; and (c) `queue_burst` / `master_restart`,
    where `SOAK_QUEUE_FULL_BACKOFF_S` (`2.5 s`) retried load tasks and re-queued work drain after restart.
- 2026-11-28: TEST-103 (CI run `45975322901` on `a255c3c7`, `ubuntu-latest` `endurance (loopback)`):
  with `TEST-102` active (`--probe-interval 6s`, `138` baseline / `160` late clean probes), all `439` probes
  succeeded and per-5-minute medians stayed flat at `26.7–28.9 ms`, yet `4_probe_p99` still failed
  (`131.578 -> 296.324 ms`, ratio `2.2521`) due to isolated shared-runner host stalls (`8` of `156` late
  samples > `100 ms`, top spikes `419.5 ms` at `2377 s` and `386.1 ms` at `2607 s`). Because even `p95`
  sits at `96.762 ms` (only `3.24 ms` below `100 ms` on `45975322901`, and `175.28 ms` on `45821686282`),
  adjusted D3 #6.4 pass/fail statistic to **`p90`** (`SOAK_PROBE_PASS_PERCENTILE = 90.0`) plus a `5 s`
  pre-fault exclusion pad (`[t_s - 5 s, end_s + 30 s]`, scaled down to `1 s` when `fault_scale < 0.25`),
  keeping `--probe-interval 6s`, `30`-sample minimum, `100 ms` floor, key `"4_probe_p99"`, and `p95`/`p99`
  diagnostic fields (`45975322901` replay: `32.592 -> 34.270 ms <= 100 ms`; `45821686282` replay:
  `late_p90_ms = 71.949 <= 100 ms`; uniform `110 ms` / `200 ms` slowdowns still fail).
  2026-11-29: after coordinator review, added the absolute bound `late_p99 <= 1000 ms` (`p99_ceiling_ok`, reason `late_p99_above_ceiling`) and the diagnostic `slow_fraction`; a synthetic late window with `8%` of probes at `1.5 s` now fails while both recorded runs (spikes `386-420 ms`) still pass (merged in PR `#500`, commit `9cbd91f8`).
- 2026-12-05: Synced Status header and Work items table with `docs/BACKLOG.md` and merged `master` PRs: `TEST-26` is `Implemented` (PR `#382`, stabilized by `TEST-103` `#500` and `TEST-106` `#537` explicit `--wait-secs` on soak probe and output submits), and `TEST-25` remains `Partial` after PR `#499` (`177d582a`, 24 h mono / 19.5 h active-worker LAN TCP soak record).
- 2026-12-05: TEST-25 full `24 h` (`86,407.5 s`) Windows 11 loopback soak record committed (`benchmarks/endurance/results/2026-12-05-soak-24h-loopback-windows-amd64-intel-core-i5-14600kf.json`, release `--features gpu-wgpu` on `master` `688ecfeb`, 3 workers incl. RTX 5060 Ti GPU `worker0`, 3 slots/worker, `--workspaces`, `--fault-scale 1.0`, `--load-scale 1.0`, `--sample-interval 30s`, `--probe-interval 6s`): `all_passed: true` (`6/6` D3 checks PASS: `78,813/78,813` tasks completed with `0` lost/duplicates/hash mismatches/submit failures/queue errors, `28` failover requeues across `12` master generations and `12/12` compactions to `24 B`, `13,613/13,613` probes ok with clean hour-2 vs hour-24 `p90` `207.11 -> 283.92 ms` [ratio `1.3709 <= 1.50`, `late_p99 = 445.78 ms <= 1000 ms`], bounded RSS/handles/caches across `2,829` samples, `0` leftover PIDs/trees, `152/152` faults ok with `0` errors; pre/post GPU `gemm_bench` `VERIFIED_OK`). `TEST-25` stays `Partial` pending an uninterrupted `24 h` 3-machine LAN TCP rerun (Q57).
