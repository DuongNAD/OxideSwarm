# Grid benchmarks (BENCH-1)

`bench_grid.py` measures the OxideSwarm grid on loopback with the binary you built. It uses only the
Python 3 standard library and runs on macOS, Linux and Windows (all three are recorded below).

```bash
cargo build --release --locked --bin oxideswarm
python3 benchmarks/grid/bench_grid.py --bin target/release/oxideswarm          # (a) and (b), about 10 minutes
python3 benchmarks/grid/bench_grid.py --bin target/release/oxideswarm --quick  # smoke run, under a minute
python3 benchmarks/grid/bench_grid.py --bin target/release/oxideswarm \
    --offload-master <HOST:PORT_OR_TICKET> --secret-file ~/.oxideswarm/cluster.secret  # (c) two-machine offload
python3 tests/test_bench_grid.py                                               # helper checks, no binary
cargo build --release --locked --bin oxideswarm --example scale_load_driver
python3 benchmarks/grid/scale_harness.py --workers 100 --submitters 10 --tasks 1000 --runs 3
python3 benchmarks/grid/scale_harness.py --workers 500 --submitters 20 --tasks 2000 --runs 3
python3 benchmarks/grid/scale_harness.py --workers 1000 --submitters 20 --tasks 2000 --runs 3
python3 benchmarks/grid/scale_harness.py --quick --no-write                     # smoke run, 64 simulated workers
python3 tests/test_scale_harness.py                                             # helper checks, no binary
python3 benchmarks/grid/bench_shard_r2_m1.py --bin target/release/oxideswarm    # (e) AX-2 Spike R2 & Measure M1 (loopback)
python3 benchmarks/grid/test_bench_shard.py                                     # AX-2 helper checks, no binary
python3 benchmarks/grid/bench_m15_quickstart.py --archive-dir <DIR>             # (f) ADOPT-3 M15 Quick start (local archive mirror)
python3 benchmarks/grid/test_bench_m15.py                                       # M15 helper checks, no binary
python3 tests/test_bench_offload.py                                             # BENCH-4 checks with fake tools
```

The two measurements on two physical machines (BENCH-4 and M1) have their own
[runbook](#runbook-bench-4-offload-and-m1-on-two-machines) at the end of this file.

Every run starts its own master and workers on `127.0.0.1` with ephemeral ports, gives each process a
private `HOME` and `USERPROFILE`, stops them through the process handles it holds (never by name) and
deletes its temporary directory. It never reads or writes the real `~/.oxideswarm`. It fails with the
reason when the master does not publish a port or a worker does not register. It writes one JSON record
to `results/<UTC date>-<os>-<arch>-<cpu>.json (no host or user name is recorded)` with the date, git commit (and whether the tree had other changes),
binary version and profile, CPU, cores, RAM, OS and kernel, network, power state, load averages before
and after, parameters, the median, minimum and maximum over the runs, and every raw run.

## What is measured

**(a) No-op task overhead, 1 to 4 workers.** The task is `true` (`cmd /c exit 0` on Windows). Each
worker runs on this machine with default settings and `RUSTY_GRID_NO_BATTERY=1`. For each worker count
a fresh cluster is started, warmed with 5 tasks, and then:

- *Latency:* 100 `oxideswarm submit --wait` processes one after the other. The figure is the client
  wall clock of that process, from spawn to exit. It includes starting the CLI, the authenticated
  connect, the submit, the master's scheduling, the worker's sandbox and process start, the result, and
  the CLI's follow-up worker-list request. It is not a master-side timestamp: the CLI does not expose one.
- *Throughput:* 300 such processes with 16 in flight, divided by the wall time of the whole batch.
- *Client floor:* the same two measurements with `oxideswarm status` instead of `submit`, which is a
  connect plus one request and no task. It shows how much of the time is the CLI and the connection
  rather than the grid. Subtract it as an estimate, not as an exact split.

Each is repeated in 3 fresh clusters per worker count; the table gives the median of the 3 runs and the
range. p99 of 100 samples is the second slowest sample, so it moves a lot.

**(b) First and repeated upload of one input tree.** A tree of 500 files (1 to 64 KiB of seeded random
bytes each, 10 directories, 16833795 bytes, seed 20261109) is submitted with `--input` and a no-op
command to one worker, three times in one cluster: first, the same tree again, and the tree with one file
changed by one byte. "Blobs sent" is the count the CLI prints (it uploads only blobs the master lacks,
design 0006). "Store growth" is the byte growth of the master's blob directory, which is the data that
crossed the connection for the upload (plus none for blobs it already held); the bytes on the wire itself
are not counted, so they include a small framing overhead on top. Wall time is the whole `submit --wait`
process: hashing, upload, the worker's fetch from the master, and the task.

## Recorded run

Record: [`results/2026-11-08-macos-arm64-apple-m5.json`](results/2026-11-08-macos-arm64-apple-m5.json). 2026-11-08 (UTC), Apple M5, 10 cores, 32 GiB, macOS
(Darwin 27.2.0), AC power, release build of `433ba81` plus this script. Loopback.

**The machine was not idle.** Other build and test agents were running: the load averages were 103, 52
and 50 before and 127, 100 and 73 after, on 10 cores. Treat every number as a pessimistic figure from a
loaded machine. The ranges are wide for that reason, and the p99 in particular includes scheduling noise
from other processes. A rerun on an idle machine is welcome and goes next to this record.

| Workers | Throughput, tasks/s (median, range) | p50 ms (median, range) | p99 ms (median, range) | Client floor: calls/s, p50 ms |
|---|---|---|---|---|
| 1 | 17.6 (17.4 to 37.0) | 26.2 (23.2 to 43.1) | 57.1 (32.7 to 821.3) | 300.2, 5.3 |
| 2 | 24.4 (23.8 to 32.6) | 29.7 (27.6 to 47.8) | 54.8 (53.3 to 107.9) | 271.5, 9.8 |
| 3 | 34.0 (10.5 to 52.4) | 33.3 (31.7 to 53.5) | 88.4 (70.4 to 141.6) | 279.4, 10.6 |
| 4 | 33.9 (19.9 to 35.0) | 31.0 (26.9 to 53.8) | 72.9 (50.2 to 288.7) | 287.7, 6.9 |

| Upload of the 500-file tree | Wall time, s (median, range) | Blobs sent | Store growth, bytes |
|---|---|---|---|
| First | 3.89 (2.10 to 5.23) | 501 of 501 | 16864821 |
| Same tree again | 0.126 (0.122 to 0.994) | 0 of 501 | 0 |
| One file changed | 0.142 (0.136 to 19.4) | 2 of 501 | 55102 |

The 501st blob is the tree manifest. Changing one file sends that file and the new manifest only.

Record: [`results/2026-12-07-macos-arm64-apple-m5.json`](results/2026-12-07-macos-arm64-apple-m5.json). 2026-12-07 (UTC), Apple M5, 10 cores, 32 GiB, macOS (Darwin 27.2.0), AC power (100%, charged), release build of `c137c5c` (`rusty-grid 0.4.8`, clean tree). Loopback, no other build/test agents running (load averages 10.26, 13.84, 10.31 before — decaying from the preceding release build — and 10.68, 13.24, 10.32 after).

| Workers | Throughput, tasks/s (median, range) | p50 ms (median, range) | p99 ms (median, range) | Client floor: calls/s, p50 ms |
|---|---|---|---|---|
| 1 | 275.3 (251.1 to 277.8) | 12.2 (12.0 to 12.7) | 17.7 (16.6 to 17.9) | 576.4, 6.1 |
| 2 | 292.2 (290.1 to 300.7) | 12.4 (12.1 to 12.5) | 18.5 (17.6 to 18.8) | 555.6, 6.4 |
| 3 | 275.5 (268.5 to 275.9) | 12.1 (11.9 to 12.1) | 18.1 (17.5 to 19.0) | 558.8, 6.3 |
| 4 | 240.3 (239.2 to 252.5) | 12.2 (12.1 to 12.3) | 17.8 (16.7 to 18.1) | 555.5, 6.3 |

| Upload of the 500-file tree | Wall time, s (median, range) | Blobs sent | Store growth, bytes |
|---|---|---|---|
| First | 1.55 (1.52 to 2.67) | 501 of 501 | 16864821 |
| Same tree again | 0.130 (0.126 to 0.135) | 0 of 501 | 0 |
| One file changed | 0.129 (0.128 to 0.141) | 2 of 501 | 55102 |

Record: [`results/2026-11-09-windows-amd64-13th-gen-intel-core-i7-1355u.json`](results/2026-11-09-windows-amd64-13th-gen-intel-core-i7-1355u.json). 2026-11-09 (UTC), 13th Gen Intel(R) Core(TM) i7-1355U (10 cores, 12 threads), 16 GiB, Windows 11 Home (10.0.26300), AC power (`Win32_Battery` `BatteryStatus=2`, 100 %), release build of `4181a6d`. Loopback.

| Workers | Throughput, tasks/s (median, range) | p50 ms (median, range) | p99 ms (median, range) | Client floor: calls/s, p50 ms |
|---|---|---|---|---|
| 1 | 50.9 (48.9 to 52.4) | 69.0 (68.5 to 77.3) | 113.5 (101.1 to 116.8) | 146.7, 30.9 |
| 2 | 45.4 (38.4 to 50.1) | 73.7 (66.1 to 91.8) | 146.9 (128.7 to 170.7) | 138.6, 26.5 |
| 3 | 47.9 (42.9 to 50.4) | 88.3 (62.6 to 90.9) | 213.6 (106.5 to 237.5) | 145.1, 28.0 |
| 4 | 48.4 (45.8 to 52.1) | 88.7 (77.5 to 93.0) | 169.6 (136.4 to 273.0) | 170.2, 25.8 |

| Upload of the 500-file tree | Wall time, s (median, range) | Blobs sent | Store growth, bytes |
|---|---|---|---|
| First | 10.85 (10.73 to 13.66) | 501 of 501 | 16864821 |
| Same tree again | 1.790 (1.565 to 1.889) | 0 of 501 | 0 |
| One file changed | 1.722 (1.421 to 1.808) | 2 of 501 | 55102 |

Record: [`results/2026-11-09-linux-arm64-docker-on-apple-m5.json`](results/2026-11-09-linux-arm64-docker-on-apple-m5.json). 2026-11-09 (UTC). Linux arm64 (kernel `7.0.14-linuxkit`) **in the Docker Desktop VM on the Apple M5 Mac** of the macOS record: 10 virtual CPUs, 8 GiB. This is not a dedicated Linux machine. The run used a release build of `92d329a`, built in a `rust:1.96-bookworm` container, and was on loopback. The load average inside the VM was 3.6 before and 2.7 after. A build was running on the Mac at the same time.

| Workers | Throughput, tasks/s (median, range) | p50 ms (median, range) | p99 ms (median, range) | Client floor: calls/s, p50 ms |
|---|---|---|---|---|
| 1 | 866.4 (767.8 to 906.5) | 6.3 (6.2 to 6.5) | 8.8 (7.9 to 17.7) | 1978.2, 1.4 |
| 2 | 1088.4 (1086.6 to 1089.7) | 6.3 (6.2 to 6.4) | 8.3 (8.1 to 11.8) | 2105.8, 1.4 |
| 3 | 1054.9 (1053.2 to 1083.9) | 6.4 (6.1 to 6.4) | 7.8 (7.1 to 8.0) | 2097.0, 1.3 |
| 4 | 1106.4 (1041.0 to 1108.9) | 6.3 (6.3 to 6.4) | 7.8 (7.3 to 9.1) | 2121.7, 1.3 |

| Upload of the 500-file tree | Wall time, s (median, range) | Blobs sent | Store growth, bytes |
|---|---|---|---|
| First | 0.222 (0.216 to 0.309) | 501 of 501 | 16864821 |
| Same tree again | 0.047 (0.045 to 0.048) | 0 of 501 | 0 |
| One file changed | 0.047 (0.047 to 0.049) | 2 of 501 | 55102 |

**Why the three records differ.** Linux starts a process and accepts a connection in about 1 ms (the
client floor). Under its loaded run, macOS took 5 to 11 ms for the same, and Windows took 26 to 31
ms. The no-op task, the CLI process per call and the worker's process start all pay that cost, so
the task overhead follows the client floor. The records also differ in hardware and in load, so they
compare machines in the state they were in, not operating systems in general.

**(c) Two-machine `cargo test` workspace offload (`--offload-master`).** Connects from the client machine
to a running two-machine cluster (`--offload-master <HOST:PORT_OR_TICKET>`, authenticating with
`--secret-file <PATH>` or `OXIDESWARM_SECRET` inside a private temporary `HOME`). For each repetition it
picks a fresh workspace name (`<prefix>-r<N>-<hex>`) and runs `oxideswarm submit --workspace <name> --wait
-- cargo <offload-cargo-args>` (default: `test -p rusty_grid_core --lib --offline`) twice from
`--offload-dir` (default: repository root):

- *Cold:* first run in the fresh workspace (syncs the tree, compiles from scratch, and runs the tests).
- *Warm:* second run in the same workspace (syncs 0 new file blobs, reuses `target/`, and prints no
  `Compiling` line).

The JSON record captures client wall clock (`wall_s`), worker-side execution time
(`worker_execution_time_ms` from `Execution Time: <N>ms`), `blobs_sent` and `blobs_total` from the
`Workspace '<name>': ...` summary line, `reused_target` on the warm run, and sanitized worker hardware/OS/link
capabilities from `oxideswarm workers --json` (omitting worker names and IDs so no host names are recorded).

**(c) Recorded run.** Record: [`results/2026-11-09-c-macos-arm64-to-windows-x86_64.json`](results/2026-11-09-c-macos-arm64-to-windows-x86_64.json).
2026-11-09 (UTC). Client and master: Apple M5, 10 cores, 32 GiB, macOS (Darwin 27.2.0), AC power, load
average about 2.5 before and after. Worker: Intel Core i7-1355U (12 threads), 16 GB, Windows 11 Home
(build 26300), `--workspaces`, `--isolation off`, a direct TCP link on one home LAN. Both binaries were
release builds of `5c9e126`; the synced tree was the local commit `8743ed1` (404 files, 10.1 MiB), run
with the default `test -p rusty_grid_core --lib --offline`, 3 repetitions.

| Run | Client wall clock, s (median, range) | Worker time, ms (median, range) | Blobs sent | `target/` reused |
|---|---|---|---|---|
| Cold | 209.6 (209.4 to 224.2) | 209171 (209092 to 223881) | 0 of 405 | no |
| Warm | 7.6 (7.3 to 7.7) | 7248 (7085 to 7279) | 0 of 405 | yes, in all 3 runs |

Every `submit` exited with code 0, which the harness requires. The cold runs sent no blobs because the master already held the tree from
the CLI and MCP runs of the [offload guide record](../../docs/guides/offload-cargo-test.md#recorded-two-machine-run)
made just before (its first run sent 405 of 405 blobs, 10.2 MiB, in a 210.7 s submit). So the cold
figure is the worker writing a fresh tree from its blob cache and compiling the dependencies from
scratch; the warm figure is a sync that changes nothing plus an incremental `cargo test`. Each warm run
took about 3.6 % of its cold run.

**(d) Simulated worker fleet load (`scale_harness.py`, `SCALE-1`).** Spawns one real `oxideswarm master`
subprocess (`--secret-file`, `--state-dir`, `--blob-dir`, ephemeral loopback ports, private `HOME` and
`USERPROFILE`) and drives `N` in-process `WorkerClient::simulated` sessions (`crates/worker/src/sim.rs`)
from `crates/cli/examples/scale_load_driver.rs`. Each simulated worker runs the full OXS-AUTH v2
handshake, ChaCha20-Poly1305 encrypted record layer, and protocol v8 state machine, while `FakeRunnerConfig`
sleeps `5 ms` per compute task instead of spawning a child OS process. Optional `SimulatedLinkStream`
impairment adds one-way base latency, uniform FIFO jitter, and per-chunk `RetransmitStall` delays.

Per fresh cluster, `scale_load_driver` measures seven phases:

1. Concurrent registration convergence across `N` workers.
2. 32 sequential unloaded `submit` probes for submit-to-assign and submit-to-complete p50/p99 latency.
3. A concurrent multi-submitter burst (`10` or `20` persistent TCP client connections sending
   `SubmitTask { wait: true }` and awaiting push `TaskCompleted` frames).
4. A `6 s` quiet heartbeat window (`3 s` heartbeat interval) with `sysinfo` master RSS and CPU sampling.
5. Simultaneous `10 MiB` input-blob fan-out from the master to `100` workers (`1000 MiB` total).
6. Simultaneous `disconnect_all()` mass reconnect storm (`500 ms` initial backoff) followed by verification tasks.
7. `journal.bin` byte size, in-process `TaskStore::open` plus `TaskQueue::attach_store_and_replay` replay
   latency, and full `oxideswarm master` subprocess restart readiness.

**(d) Recorded runs.** `2026-11-14` (UTC), `Intel(R) Core(TM) i5-14600KF`, 20 logical CPUs, `47.79` GiB RAM,
Windows `amd64`, AC power, release build of `3d6b35eb`, 3 fresh clusters per scenario:

- 100w loopback: [`results/2026-11-14-scale1-windows-amd64-100w.json`](results/2026-11-14-scale1-windows-amd64-100w.json)
- 500w loopback: [`results/2026-11-14-scale1-windows-amd64-500w.json`](results/2026-11-14-scale1-windows-amd64-500w.json)
- 1000w loopback: [`results/2026-11-14-scale1-windows-amd64-1000w.json`](results/2026-11-14-scale1-windows-amd64-1000w.json)
- 100w impaired (`25+10 ms`, `1 %` loss): [`results/2026-11-14-scale1-windows-amd64-100w-imp-25ms-10ms.json`](results/2026-11-14-scale1-windows-amd64-100w-imp-25ms-10ms.json)

| Scenario | Registration, ms | Unloaded assign p50 / p99, ms | Burst throughput, tasks/s | Burst assign p50 / p99, ms | Reconnect storm, ms |
|---|---|---|---|---|---|
| 100w loopback (10 sub, 1000 tasks) | 153.7 (124.5 to 156.5) | 30.89 (30.89 to 31.06) / 32.27 (32.00 to 32.43) | 160.2 (159.0 to 160.4) | 31.11 (30.98 to 31.12) / 32.60 (32.32 to 46.54) | 635.5 (629.5 to 657.1) |
| 500w loopback (20 sub, 2000 tasks) | 233.8 (219.8 to 246.4) | 31.01 (30.89 to 31.22) / 32.64 (32.43 to 47.17) | 375.2 (369.2 to 382.8) | 17.07 (16.97 to 17.26) / 33.31 (33.19 to 46.24) | 639.6 (629.9 to 655.8) |
| 1000w loopback (20 sub, 2000 tasks) | 340.7 (311.7 to 344.3) | 16.46 (16.45 to 16.57) / 32.65 (17.67 to 32.89) | 419.7 (418.6 to 420.2) | 17.44 (17.42 to 17.47) / 33.45 (33.10 to 33.62) | 641.5 (636.7 to 654.5) |
| 100w impaired (`25+10 ms`, `1 %` loss, 10 sub, 500 tasks) | 466.6 (465.3 to 483.3) | 62.71 (62.61 to 63.20) / 78.88 (78.33 to 125.35) | 60.6 (60.1 to 60.6) | 62.75 (62.73 to 62.91) / 108.33 (91.05 to 123.36) | 900.4 (876.1 to 936.5) |

| Scenario | Steady / Peak RSS, MiB | Peak master CPU, % | Quiet heartbeats (acks/s, rx / tx B/s) | `100 x 10 MiB` fan-out (ms, MiB/s) | Journal bytes / replay / restart, ms |
|---|---|---|---|---|---|
| 100w loopback | 25.7 (25.7 to 26.5) / 507.4 (467.9 to 658.7) | 917.7 (884.0 to 1341.7) | 33.2, 1396 / 2859 | 1592.8 (1539.8 to 1700.0), 627.84 (588.22 to 649.43) | 753548 / 10.71 (10.48 to 12.49) / 29.86 (27.51 to 35.28) |
| 500w loopback | 55.7 (55.0 to 57.7) / 676.7 (650.1 to 843.1) | 1192.9 (869.6 to 1367.2) | 166.5, 6995 / 14323 | 1539.9 (1517.1 to 1554.3), 649.41 (643.39 to 659.14) | 1372548 / 16.73 (16.58 to 18.79) / 33.52 (32.86 to 37.10) |
| 1000w loopback | 87.6 (86.5 to 87.8) / 537.3 (512.8 to 845.3) | 1032.1 (1009.1 to 1266.3) | 336.8, 14145 / 28577 | 1524.9 (1517.9 to 1584.5), 655.80 (631.12 to 658.82) | 1372548 / 19.53 (16.47 to 20.11) / 34.32 (27.21 to 36.89) |
| 100w impaired | 25.6 (24.8 to 26.2) / 592.7 (583.2 to 593.8) | 1537.5 (1296.6 to 1550.4) | 33.3, 1397 / 2861 | 25492.6 (25456.8 to 25561.4), 39.23 (39.12 to 39.28) | 444048 / 8.62 (8.46 to 8.68) / 31.10 (29.77 to 34.28) |

All 12 runs finished with `0` failed burst tasks and `0` failed post-reconnect tasks (`646` median
simulated packet-loss stalls in the impaired run, range `643` to `654`). Peak master RSS (`507` to
`845 MiB` vs `25.6` to `87.6 MiB` steady) occurs during simultaneous `100 x 10 MiB` `GetBlob` fan-out.

**(d) Post-`SCALE-2` recorded runs.** `2026-11-15` (UTC), same machine (`Intel(R) Core(TM) i5-14600KF`,
20 logical CPUs, `47.79` GiB RAM, Windows `amd64`, AC power), release build of `ec228a01` (with `WorkerIndex`,
`FairShareQueues`, `SCAN_PAGE = 512`, `DEFAULT_MASTER_MAX_BATCH_SIZE = 1024`, dashboard receiver guards,
and single-flight batched `ColdResultStore` active), 3 fresh clusters per scenario:

- 500w loopback (post-`SCALE-2`): [`results/2026-11-15-scale2-windows-amd64-500w.json`](results/2026-11-15-scale2-windows-amd64-500w.json)
- 1000w loopback (post-`SCALE-2`): [`results/2026-11-15-scale2-windows-amd64-1000w.json`](results/2026-11-15-scale2-windows-amd64-1000w.json)

| Scenario | Registration, ms | Unloaded assign p50 / p99, ms | Burst throughput, tasks/s | Burst assign p50 / p99, ms | Reconnect storm, ms |
|---|---|---|---|---|---|
| 500w loopback (`SCALE-2`, 20 sub, 2000 tasks) | 251.7 (233.9 to 265.2) | 16.69 (16.63 to 16.77) / 30.69 (29.59 to 40.86) | 409.1 (403.3 to 412.8) | 17.47 (17.42 to 17.51) / 33.69 (33.67 to 34.17) | 653.8 (648.7 to 654.7) |
| 1000w loopback (`SCALE-2`, 20 sub, 2000 tasks) | 359.0 (358.9 to 374.6) | 17.67 (17.67 to 17.74) / 32.23 (31.98 to 34.14) | 414.4 (413.2 to 417.9) | 18.91 (18.81 to 18.97) / 35.35 (34.58 to 36.46) | 643.0 (642.9 to 676.1) |

| Scenario | Steady / Peak RSS, MiB | Peak / Steady master CPU, % | Quiet heartbeats (acks/s, rx / tx B/s) | `100 x 10 MiB` fan-out (ms, MiB/s) | Journal bytes / replay / restart, ms |
|---|---|---|---|---|---|
| 500w loopback (`SCALE-2`) | 57.2 (55.5 to 57.2) / 683.3 (615.2 to 805.5) | 983.5 (892.7 to 1316.3) / 3.79 (1.64 to 7.18) | 166.3, 6985 / 14303 | 1529.6 (1525.6 to 1530.0), 653.77 (653.61 to 655.47) | 1372548 / 51.36 (49.60 to 52.92) / 62.03 (59.70 to 63.26) |
| 1000w loopback (`SCALE-2`) | 91.8 (91.6 to 97.4) / 749.2 (747.3 to 770.4) | 918.1 (855.2 to 1086.4) / 2.82 (1.75 to 6.14) | 336.0, 14114 / 28227 | 1495.6 (1461.6 to 1526.1), 668.61 (655.27 to 684.16) | 1372548 / 55.52 (54.23 to 55.57) / 61.37 (59.14 to 81.60) |

All 6 post-`SCALE-2` runs finished with `0` failed burst tasks and `0` failed post-reconnect tasks.
Compared against the `SCALE-1` baseline on the same host, `500w` burst throughput rises from `375.2` to
`409.1` tasks/s (`+9.0 %`), `500w` unloaded assign p50 drops from `31.01` to `16.69 ms` (`-46.2 %`),
and `1000w` maintains `414.4` tasks/s with `91.8 MiB` steady master RSS while holding full fair-share
queues, bitset worker indexing, and durable cold-result spilling.

**(e) Sharded test runs (`AX-2`, Spike `R2` & Measure `M1`).** `2026-11-22` (UTC), Apple M5 (`10` cores, `32 GiB`, macOS `arm64`, AC power, single-host loopback `127.0.0.1` — NOT 3 physical machines), release build of `oxideswarm` (`rusty-grid 0.4.4`), running `725` compiled `--lib` unit tests (`rusty_grid_core` + `rusty_grid_master`, `worker_threads=2`, `1` warmup + `3` measured runs per worker count):

- Record: [`results/2026-11-22-r2-m1-macos-arm64-apple-m5.json`](results/2026-11-22-r2-m1-macos-arm64-apple-m5.json)

| Workers | R2 `submit` wall, s (median, range) | M1 `shard` wall, s (median, range) | M1 `waited_ms` (median) | M1 `task_time_sum_ms` (median) |
|---|---|---|---|---|
| 1 | 56.05 (54.78 to 68.18) | 54.85 (52.46 to 65.24) | 54846 | 54843 |
| 2 | 37.47 (34.37 to 37.54) | 34.36 (34.18 to 36.01) | 34351 | 62004 |
| 3 | 27.32 (25.18 to 27.84) | 27.76 (25.54 to 28.11) | 27754 | 70305 |

- **Spike `R2` (`submit --wait`)**: `3` loopback workers saved **`51.26 %`** wall time vs `1` worker (`27.32 s` vs `56.05 s`), clearing design `0056`'s `>= 30 %` stop-rule threshold (`stop_rule_triggered: false`).
- **Measure `M1` (`oxideswarm shard`)**: `3` loopback workers ran in **`0.5061x`** of `1`-worker median time (`27.76 s` vs `54.85 s`; minimum `25.54 s`, `0.466x`) on a loaded host (`load_average_before: [7.44, 14.24, 12.48]`), where shared-CPU contention raised `task_time_sum_ms` from `54.8 s` (`1w`) to `70.3 s` (`3w`).

**(f) Scripted time to first result (`ADOPT-3`, Measure `M15`).** Cold Quick start runs from fresh empty `HOME`/`USERPROFILE` directories against a local `127.0.0.1` HTTP mirror serving real `v0.4.4` release archives and `SHA256SUMS` (`3` runs per platform, `dirty_tree: false`):

| Platform | Commit | Hardware / environment | `attestation_checked` | `install_s` | `master_ready_s` | `worker_ready_s` | `first_submit_s` | `total_s` (median, range) | Record |
|---|---|---|---|---|---|---|---|---|---|
| Windows 11 `AMD64` | `c0d86c6a` | Intel Core i7-1355U (`12` threads, `15.69 GiB`, non-elevated) | `true` (`3/3`) | `6.378` (`5.789–6.564`) | `1.553` (`1.437–1.565`) | `0.355` (`0.301–0.379`) | `0.194` (`0.128–0.464`) | `8.551` (`7.939–8.641`) | [`results/2026-11-24-m15-windows-amd64.json`](results/2026-11-24-m15-windows-amd64.json) |
| macOS `arm64` | `2738cc00` | Apple M5 (`10` cores, `32 GiB`, Darwin `27.2.0`, AC power) | `true` (`3/3`) | `7.819` (`7.677–8.358`) | `0.337` (`0.301–0.342`) | `0.361` (`0.352–0.698`) | `0.010` (`0.010–0.013`) | `8.727` (`8.525–9.031`) | [`results/2026-11-24-m15-macos-arm64.json`](results/2026-11-24-m15-macos-arm64.json) |
| Linux `amd64` (Docker) | `2738cc00` | `rust:1.96 --platform linux/amd64` on Apple M5 (Rosetta/emulation, `10` vCPUs, `7.75 GiB`, no `gh`) | `false` (`SHA256SUMS` `3/3`) | `0.808` (`0.794–0.816`) | `0.112` (`0.105–0.112`) | `0.416` (`0.406–0.418`) | `0.098` (`0.097–0.099`) | `1.434` (`1.412–1.445`) | [`results/2026-11-24-m15-linux-amd64.json`](results/2026-11-24-m15-linux-amd64.json) |

**(g) Sharded test runs on three workers (`AX-2`, `R2` and `M1`).** Record:
[`results/2026-11-24-r2-m1-3workers-macos-windows-linux.json`](results/2026-11-24-r2-m1-3workers-macos-windows-linux.json)
(`date_utc` `2026-11-23T23:38:38Z`). Workers: the Apple M5 Mac (10 cores, 32 GiB), a Windows `x86_64`
PC (20 logical CPUs, about 48 GiB) and a Linux `arm64` worker in a Docker container **on the same Mac**
(10 virtual CPUs, about 8 GiB), over a LAN by TCP, all with `--isolation off`. `rusty-grid 0.4.4`,
release profile, commit `720106d8` with a modified tree. The task was the workspace `--lib` tests in
a debug build (1391 listed on macOS, 1347 on Windows, 1389 on Linux), with 1 warm-up and 3 measured
runs per configuration.

| Measure | 1 worker (Mac), s (median, range) | 3 workers, s (median, range) | Result |
|---|---|---|---|
| `R2`, `submit` | 136.04 (135.19 to 138.64) | 99.05 (97.31 to 99.95) | saved 27.18 %: under the 30 % threshold, so the stop rule **triggered** |
| `M1`, `shard`, 3 shards | 137.49 (134.50 to 138.75) | 89.35 (88.06 to 89.39) | 0.6499 of the 1-worker time: the target of at most 0.5 was **missed** |
| `M1`, `shard`, 6 shards | 137.49 (134.50 to 138.75) | 81.50 (81.20 to 84.39) | 0.5928: missed |

Read it with these limits:

- The stop rule written into the record is "R2 savings < 30% triggers guide-only stop rule".
- **Three workers were two physical machines.** The Linux container shared the Mac's cores with the
  Mac worker. The Mac's load average was about 4.5 before and 21.8 after.
- **The record predates `oxideswarm shard --build-once` with plain Cargo** (`--build-once-mode cargo`,
  pull request 584). Every shard ran its own Cargo build step: about 50 s per shard in the 3-worker
  runs, against about 33 to 37 s in the 1-worker runs. With 3 shards, `task_time_sum_ms` rose from
  137312 to 253353 (medians). It says nothing about the time with `--build-once`.
- Each operating system lists a different number of tests, so the shards of one run do not add up to
  exactly the set that one machine runs.

## Limits

- (a) and (b) run on one machine over loopback: no network cost, no NAT, no relay, no cluster secret (loopback runs
  unauthenticated and unencrypted, so no handshake or AEAD cost). It says nothing about a LAN or the Internet.
- Throughput is measured through separate CLI processes, so it is limited by process start, not only by
  the master. A client that keeps one connection open would show a different, probably higher, figure.
  The "client floor" columns bound that effect; they do not remove it.
- Throughput does not rise cleanly with workers here: the clients, the master and the workers all share
  the same cores, and the machine was loaded. Do not read the table as a scaling curve.
- Workers use the default below-normal task priority and a fresh sandbox per task; a no-op task is the
  cheapest possible task. Real tasks add their own run time.
- No other scheduler was run, so these figures are not a comparison with any other system.
- (c) is one pair of machines on one LAN, a single worker and one crate: it shows what a reused `target/` saves, not how the grid scales, and a
  relayed or Internet link would add transfer time to a first run.
- (d) isolates the master's control plane, blob store and journal by running simulated workers in one driver process on the same host over loopback (or user-space stream delays): it skips per-task OS process spawn, sandbox setup, and real multi-host NIC/router queues, and submit-to-assign timestamps include the Windows timer and scheduler quantum (~15.6 ms).
- (e) runs on **single-host loopback (`127.0.0.1`) only; NOT 3 physical machines**: all 3 workers, the master, and the CLI client share one machine's CPU cores (`10` cores), memory bus, and disk, and the run experienced background host load (`load_average_before: [7.44, 14.24, 12.48]`). These numbers validate `oxideswarm shard` scheduling, overhead, and relative sharding speedup under loopback contention; they do not claim 3 physical machines.
- (f) runs on one machine over loopback (`127.0.0.1`) downloading the release archive from a local `127.0.0.1` HTTP server (`OXIDESWARM_DOWNLOAD_BASE`), so `install_s` excludes public Internet download latency while still running real `gh attestation verify` network calls where `gh` is present and authenticated (`GH_CONFIG_DIR` preserved for `install.sh` only on Unix while keeping `HOME` and `OXIDESWARM_HOME` isolated); on Windows it places temporary run directories under `%LOCALAPPDATA%` rather than `%TEMP%` because the test host's `%TEMP%` carries extra account SIDs on its ACL; and the Linux record ran under Docker `linux/amd64` emulation on Apple Silicon without `gh` installed.

## Runbook: BENCH-4 offload and M1 on two machines

`bench_offload.py` (BENCH-4, [design 0093](../../docs/design/0093-benchmarks-worth-showing.md) D3) and
`bench_shard_r2_m1.py --build-once` (M1) produce the two records of
[design 0125](../../docs/design/0125-plan-after-0-5-0.md) D2. The three arms of BENCH-4
are [measured](#recorded-so-far-bench-4), and so is [M1](#recorded-so-far-m1).
The Mac is "the laptop". The Windows PC does the offloaded work and also runs the master, so that the
client processes are all that OxideSwarm costs the Mac.

### What each record holds

- **Arms.** `L-mac` and `L-win`: the two commands of W3 run locally. `O`: the same commands run from the
  Mac with `submit --workspace` on the Windows worker. Each command runs cold (fresh target folder), warm,
  and after a one-line edit of `crates/core/src/lib.rs` in a temporary copy of the commit. One warm-up
  cycle is recorded and not counted; three cycles are measured.
- **CPU seconds** of the client process tree. On macOS and Linux they come from `os.wait4`: the command and
  every descendant that its parent waited for. Detached or still running processes are missed. On Windows
  they come from job object accounting: every process created in the job. Processes started by a service or
  already running (antivirus, `mspdbsrv`) are missed. A master or worker on the same machine is not counted.
- A cold offload is a fresh remote target folder. Source blobs that the master already holds are not sent
  again; each step records how many blobs were sent.

### Recorded so far: BENCH-4

2026-12-24, commit `b10720d3` (0.5.1), Rust 1.96.0, harness of `f6f27ffa`. All 18 measured steps of each
run succeeded. `O` ran twice. Median of 3 (minimum to maximum) of the wall time in seconds:

| Command | Phase | `L-mac`: Mac alone | `L-win`: PC alone | `O`, run 1 | `O`, run 2 (quieter PC) |
|---|---|---|---|---|---|
| `cargo test -p rusty_grid_core --lib --offline` | cold | 34.56 (32.43 to 47.55) | 69.98 (68.18 to 75.02) | 79.72 (76.73 to 88.16) | 65.27 (63.60 to 66.06) |
| | warm | 7.85 (7.74 to 8.29) | 6.27 (6.24 to 6.36) | 6.62 (6.40 to 6.90) | 6.33 (6.30 to 6.45) |
| | after the edit | 10.30 (10.17 to 10.59) | 11.06 (11.00 to 11.34) | 11.55 (11.48 to 12.14) | 10.87 (10.63 to 10.95) |
| `cargo build --release --locked --bin oxideswarm` | cold | 191.15 (189.91 to 201.38) | 410.75 (397.75 to 412.87) | 417.49 (403.52 to 420.20) | 385.14 (358.98 to 393.89) |
| | warm | 0.42 (0.32 to 0.44) | 0.52 (0.48 to 0.69) | 0.69 (0.69 to 1.13) | 0.82 (0.65 to 0.86) |
| | after the edit | 141.43 (133.90 to 152.66) | 299.52 (299.37 to 300.40) | 306.50 (305.46 to 313.49) | 269.37 (266.68 to 284.82) |

CPU seconds of the client process tree after the edit (median): 21.51 for the test and 347.35 for the
build in `L-mac`; 0.07 and 0.08 in run 1 of `O`, 0.08 and 0.08 in run 2.

Records: [`L-mac`](results/2026-12-24-bench4-l-mac-macos-arm64.json) (Apple M5, 10 cores, 32 GB),
[`L-win`](results/2026-12-24-bench4-l-win-windows-amd64.json) (Intel Core i5-14600KF, 20 threads, 48 GB),
[`O` run 1](results/2026-12-24-bench4-o-macos-arm64.json) and
[run 2](results/2026-12-24-bench4-o-repeat-macos-arm64.json) (the same two machines on one LAN).

**Verdict: the second row of D2.** Offload did not save time on these machines. It kept the laptop free.

- **Offload was not faster here.** After the edit it took 1.06 times (test) and 1.90 times (build) as long
  as the Mac alone in run 2, and 1.12 and 2.17 times in run 1. The first row of D2 asks for at most 0.7.
  The PC alone needs 2.12 times as long as the Mac for this build.
- **The laptop stays free.** The Mac spent less than a tenth of a CPU second per command. D2 asks for at
  most a tenth of the local CPU seconds.
- **The grid added little.** The client's wall time was 0.2 to 0.4 s longer than the run on the worker in
  run 1, and 0.2 to 1.2 s in run 2.

Read it with these conditions:

- One pair of machines and one repository. A slower laptop or a faster worker changes the ratio.
- **Why `O` ran twice.** The rule was fixed before the first run: if `O` misses the first row and the other
  load on the PC was above that of `L-win` (3.0 threads on average), it is measured again on a quieter PC.
  That load was 3.2 in run 1 and 1.5 in run 2. The master held no task back in either run.
- In run 2 the PC was quieter than in `L-win`, and `O` was faster than `L-win` in the cold and edited
  steps. This does not mean that offload beats running on the PC itself.
- In `O`, "cold" is a fresh target folder on the worker. The source was already there from the warm-up
  cycle, so no time for the first upload is included. After the edit, 125 KiB were sent.
- The machines were quiet, not idle. Other programs used 1.5 of the 10 cores of the Mac on average in
  `L-mac`, 2.0 in run 1 and 0.4 in run 2; `L-win` had 2.2 to 5.3 of the 20 threads in use. The highest
  samples on the PC were the antivirus during the cold builds.
- An idle master of an older version stayed up on the PC during `L-win`, so step 1 of the order below was
  not met to the letter.
- `load_average` of `L-win` is empty because Windows does not provide it.

### Recorded so far: M1

2026-12-24 (UTC), `oxideswarm` 0.5.1 (release build), harness and tested source of `f6f27ffa`, the same two
machines as BENCH-4. `shard --count 6 --build-once` on the unit tests of `rusty_grid_core`, a debug build,
without the tests that the runbook skips. One warm-up, then 3 runs that alternated between the three
configurations. All 12 runs succeeded. Record: [`M1`](results/2026-12-24-m1-build-once-macos-windows.json).

| Configuration | Wall, s (median, range) | Of that, the longest build task, s |
|---|---|---|
| Mac alone | 38.69 (37.21 to 44.35) | 26.7 to 32.2 |
| Windows PC alone | 88.90 (85.90 to 94.60) | 73.0 to 81.1 |
| Both | 89.50 (84.53 to 89.94) | 75.2 to 79.8 (Windows) |

**Verdict: the last row of the M1 table of D2.** Two machines took 2.31 times as long as the faster machine
alone. The [guide](../../docs/guides/sharded-runs.md) says when not to shard.

- **The slower build set the time.** Each operating system compiles its own test programs, and the shards
  start only when every build is done. The Windows build alone took about twice as long as the whole run on
  the Mac.
- **The suite is short.** The plan, written before the run, expected a ratio above 0.7 for this reason. It
  is one small crate. It says nothing about a long suite, or about two machines with the same system, which
  share one build.
- **The machines were not idle.** Other programs used 3.1 of the 10 cores of the Mac on average, 8.0 at
  most, and 5.4 of the 20 threads of the PC, 6.9 at most. The rule for a repeat was fixed before the first
  result: a ratio within 0.05 of 0.5 or 0.7, or a
  configuration that spreads by more than 25 %. Neither applied.
- **The master held a task back three times,** because a machine was above 85 % CPU. By the times of the
  runs, all three fell at the start of the first two runs with both machines. The third such run had none
  and took 84.53 s, 2.18 times the median of the Mac alone, so the row stays the same.

### Before the run (a person does these)

1. Choose `<COMMIT>`, a full commit id, and check it out on both machines.
2. Install the same Rust toolchain on both (`rustup toolchain install 1.96.0`), Python 3 and Git.
3. Build the binary of that commit on both: `cargo build --release --locked --bin oxideswarm`.
4. Plug both machines in, set them not to sleep, and close builds, editors with a language server, coding
   agents, sync and backup tools. Both must stay idle for the whole run.
5. Keep about 40 GB free on the Windows PC and 15 GB on the Mac.
6. Do not set `RUSTC_WRAPPER` (no `sccache`) in the Cargo configuration of either machine.

The cluster below is a new one. It has its own state folder, secret and port, and does not read or change
the real `~/.oxideswarm`. Stop it and delete its folder after the run. On Windows, put it where other
accounts cannot change files: the worker refuses such a sandbox folder and exits, and `submit --wait` then
waits for a worker.

### Order of the arms

1. `L-win`, before any cluster process runs on the Windows PC.
2. `L-mac`, on the idle Mac.
3. Start the cluster, then `O` from the Mac.
4. Add the Mac worker, then M1.

Expect roughly an hour for each BENCH-4 arm, and one to two hours for M1. These are estimates from
earlier builds of this repository, not measurements of this harness.

### 1. Arm L-win (Windows PowerShell)

```powershell
cd <REPO_DIR>
git checkout <COMMIT>
$env:RUSTUP_TOOLCHAIN = "1.96.0"
python benchmarks\grid\bench_offload.py local --arm L-win --commit <COMMIT>
```

The record is written to `benchmarks\grid\results\<date>-bench4-l-win-windows-amd64.json`. Copy it to the
Mac by hand.

### 2. Arm L-mac (Mac)

```bash
cd <REPO_DIR>
export RUSTUP_TOOLCHAIN=1.96.0
python3 benchmarks/grid/bench_offload.py local --arm L-mac --commit <COMMIT>
```

### 3. The cluster and arm O

On the Windows PC, in a first PowerShell window. Set `CARGO_HOME` and `RUSTUP_HOME` before `USERPROFILE`
changes:

```powershell
$B = "$env:TEMP\bench4"
New-Item -ItemType Directory -Force "$B\home" | Out-Null
$env:CARGO_HOME = "$env:USERPROFILE\.cargo"
$env:RUSTUP_HOME = "$env:USERPROFILE\.rustup"
$env:RUSTUP_TOOLCHAIN = "1.96.0"
$env:USERPROFILE = "$B\home"
$env:HOME = "$B\home"
$env:OXIDESWARM_HOME = "$B\home"
.\target\release\oxideswarm.exe secret generate --out "$B\cluster.secret"
.\target\release\oxideswarm.exe master --listen 0.0.0.0:<PORT> --dashboard-port 0 --secret-file "$B\cluster.secret" --blob-dir "$B\blobs"
```

In a second window, after the same `$B` and `$env:` lines. Unset the build variables of your account first:
the local arms do not use them, and a worker up to `0.5.1` passes `CARGO_TARGET_DIR` on to the tasks, which
then build outside the workspace:

```powershell
"CARGO_TARGET_DIR","CARGO_BUILD_TARGET_DIR","CARGO_BUILD_BUILD_DIR","RUSTC_WRAPPER","RUSTFLAGS","CARGO_BUILD_JOBS" |
    ForEach-Object { Remove-Item "Env:$_" -ErrorAction SilentlyContinue }
.\target\release\oxideswarm.exe worker --master 127.0.0.1:<PORT> --secret-file "$B\cluster.secret" --name bench4-win --workspaces --workspace-root "$B\ws" --sandbox-base-dir "$B\sandboxes" --isolation off --no-portal --no-gpu
```

A person must:

- pick `<PORT>` that is free and is not the port of another cluster (not 8088);
- allow the Windows firewall prompt for the private network;
- carry `cluster.secret` to the Mac by hand (USB stick), into a private folder such as `~/bench4/`
  (`chmod 600`). Never send it by chat or mail.

`--isolation off` leaves the tasks unconfined, the same as the local arms, and lets `cargo fetch` fill the
worker's cache. Use it only for this private cluster of your own two machines.

On the Mac, with `<MASTER_ADDR>` = the LAN address of the Windows PC and `<PORT>`:

```bash
python3 benchmarks/grid/bench_offload.py offload --commit <COMMIT> \
    --master <MASTER_ADDR> --worker bench4-win --secret-file ~/bench4/cluster.secret
```

Keep the master's default `--max-host-cpu-pct`. A master holds a task back while the worker's machine is
above 85% CPU, and that wait is part of the measured time. In a rehearsal on a busy Mac a 30 ms task waited
14 s for this reason, so an idle worker machine matters. The master logs each hold-back.

The script first checks that the worker is connected with workspaces and `cargo`, records its `cargo` and
`rustc` versions, and runs `cargo fetch --locked` on it without timing it.

### 4. Verdict of BENCH-4

```bash
python3 benchmarks/grid/bench_offload.py summary <L_MAC_JSON> <L_WIN_JSON> <O_JSON>
```

It prints every median and the row of design 0125 D2. The row is decided by the medians after the edit:
`O` wall at most 0.7 of `L-mac` wall for both commands; otherwise `O` client CPU at most a tenth of `L-mac`
CPU for both commands; otherwise the third row. A missing arm, a failed step, a rehearsal record, fewer
than 3 measured cycles, or arms of different commits give `incomplete`. A failed arm keeps its record:
publish it, fix the cause, and run that arm again into a new file.

### 5. M1 with `shard --build-once`

Keep the Windows cluster. On the Mac, start a second worker with its own state folder, in another terminal:

```bash
mkdir -p ~/bench4/home && export CARGO_HOME="$HOME/.cargo" RUSTUP_HOME="$HOME/.rustup" RUSTUP_TOOLCHAIN=1.96.0
HOME=~/bench4/home OXIDESWARM_HOME=~/bench4/home ./target/release/oxideswarm worker \
    --master <MASTER_ADDR> --secret-file ~/bench4/cluster.secret --name bench4-mac --workspaces \
    --workspace-root ~/bench4/ws --sandbox-base-dir ~/bench4/sandboxes --isolation off --no-portal --no-gpu
```

No other worker may be connected. A Linux container on the Mac does not count as a machine. Then:

```bash
python3 benchmarks/grid/bench_shard_r2_m1.py --bin target/release/oxideswarm --master <MASTER_ADDR> \
    --secret-file ~/bench4/cluster.secret --build-once --workers bench4-win bench4-mac \
    --packages rusty_grid_core --skip-tests window_tests wire_layout_tests \
    skip_serializing_if_is_kept_off_bincode_types workspace_and_all_crates_inherit_msrv_1_96
```

`--skip-tests` is needed (a known limit of `--build-once`, see [sharded runs](../../docs/guides/sharded-runs.md)): these tests of `rusty_grid_core` read files through the compile-time
`env!("CARGO_MANIFEST_DIR")`, which is the builder's sandbox and is gone when a shard runs. In a loopback
rehearsal of `-p rusty_grid_core` they failed without the option. The command above therefore measures that
crate only. Without `--packages` the whole workspace is tested; other crates use the same macro in places
and were not tried, so settle the package and skip lists before the first counted run. The record holds
both lists.

It fills both Cargo caches, then runs `shard --count 6 --build-once` on each worker alone and on both, with
one uncounted warm-up and 3 measured runs (`--packages` limits the test suite; `--shard-counts` changes the
count, and the first count decides). The baseline is the faster machine alone. The record names each
builder by operating system and architecture and ends with the row of the M1 table of design 0125 D2.
The arms of BENCH-4 must be finished before the Mac worker starts.

### After the run

Commit the record files under `benchmarks/grid/results/`, whatever they show (Q122). Stop the three
processes with Ctrl-C and delete `bench4` on both machines.
