# 0103: Sharded runs and Rust build-once mode (`AX-2`)

Status: Implemented
Created: 2026-11-22    Updated: 2026-11-22

## Summary

`oxideswarm shard --count <N>` and the MCP `shard` tool fan out `N` parallel shard tasks over Protocol 10 without changing the wire format or master store. A `ListWorkers` pre-flight check fails fast when zero eligible workers match, Smooth Weighted Round-Robin spreads shards proportionally to `slots:<n>` tags while injecting 1-based `OX_SHARD_INDEX` and `OX_SHARD_TOTAL`, and `--build-once` builds one `cargo nextest archive` per `(os, arch)` and passes the output `BlobFile` in shard `Task::inputs` alongside a pure-`std` JUnit XML merger (`--junit-out`).

## Context

- [Design 0056](0056-frontier-program.md) (`D2` part `A2`, `R2`, `M1`) specifies client-side sharded runs (`oxideswarm shard --count <n>`), runner recipes, `--build-once` via `cargo nextest archive` / `--workspace-remap`, and JUnit XML merging with zero wire changes.
- [Design 0101](0101-matrix-fanout.md) (`AX-1`) introduced `crates/cli/src/matrix.rs` primitives (`listed_as_connected`, `worker_matches_cell`, `safe_deadline`, `ensure_non_symlink_cell_dir`, `CellStatus`) and `RunSummary` (`crates/cli/src/run_summary.rs`).
- Master's `WeightedLeastLoaded` scheduler (`crates/master/src/scheduler.rs`) ranks candidates by `load / cpu_cores` rather than `advertised_slots`, so client-side SWRR worker pinning ensures proportional `slots:<n>` spreading (`crates/core/src/placement.rs`) and `(os, arch)` archive affinity.
- `crates/worker/src/runner/workloads.rs` forbids combining `Task::workspace` with `Task::inputs` or `Task::staged_files`, and `WorkspaceGuard` serializes per workspace, so `--build-once` shard tasks use `Task::inputs` (`TreeManifest` + archive `BlobFile`) instead of `Task::workspace`.
- Master `pin_result_outputs` (`crates/master/src/server/tasks_and_blobs.rs`) retains `TaskResult::outputs` blobs for `DEFAULT_OUTPUT_PIN_RETENTION` (`600` s), and `admit_blob_task` re-pins `Task::inputs` directly from `BlobStore` without client download or re-upload.

## Goals

- G1. Run `N` (`1..=256`) parallel shard tasks from `oxideswarm shard` and MCP `shard`, injecting 1-based `OX_SHARD_INDEX` (`1..=N`) and `OX_SHARD_TOTAL` (`N`).
- G2. Fail immediately via `ListWorkers` pre-flight when zero eligible workers match, before scanning or uploading blobs.
- G3. Spread shards across eligible workers proportionally to `slots:<n>` tags (falling back to `cpu_cores`) via Smooth Weighted Round-Robin (`spread_shards_swrr`).
- G4. Support Rust `--build-once`: scan source once with `.gitignore` awareness (skipping `.git` and top-level `target/`), build one `cargo nextest archive` per distinct `(os, arch)`, abort remaining builders on failure before dispatching shards, and attach the archive `BlobFile` + source `TreeManifest` via `Task::inputs`.
- G5. Support `--fail-fast` (`CancelTask` to sibling in-flight shards), per-shard `--output-dir/<shard_slug>/` symlink-safe isolation, and pure-`std` `--junit-out` JUnit XML merging.
- G6. Preserve Protocol 10 (`PROTOCOL_VERSION_CURRENT = 10`) and Store v4 (`STORE_FORMAT_VERSION = 4`) invariance.

## Non-goals

- Modifying wire structs, adding batch RPCs, or altering Master durable journal layout (`AX-3` and `CACHE-1` are separate items).
- Cross-run persistent build caching across separate invocations (`CACHE-1`).
- Combining `--workspace` with `--build-once`, `--input`, or multi-worker sharding.

## Design

### D1: CLI and MCP surface (`crates/cli/src/cli_app/shard.rs`, `crates/cli/src/mcp/shard.rs`)

- **CLI**: `Commands::Shard(ShardArgs)` in `crates/cli/src/cli_app.rs` exposes `--count`, `--build-once`, `--build-source`, `--junit-out`, `--junit-glob`, `--output-dir`, `--fail-fast`, `--json`, placement/resource/env/input/output/workspace/auth flags matching `SubmitArgs`, and trailing `-- <ARGS...>`.
- **MCP**: `crates/cli/src/mcp.rs` registers a flat-schema `shard` tool (`required: ["count"]`, no top-level `anyOf`/`oneOf`/`allOf`) with `-32602` validation in `validate_tool_arguments`, `ctx.cancel_rx` cancellation, `state.record_submitted`, bounded per-shard output (`split_stream_budgets` + `truncate_stream_for_llm`), and working-directory confinement for `files`, `workspace`, `output_dir`, `build_source`, and `junit_out`.

### D2: `OX_SHARD_INDEX`, `OX_SHARD_TOTAL`, and `slots:` SWRR spreading (`crates/cli/src/shard.rs`)

- `filter_eligible_workers` filters `ListWorkers` results using `listed_as_connected` and `worker_matches_cell` (plus `tool:cargo-nextest*` / `tool:cargo` resolution in `--build-once` mode), failing fast if zero workers match.
- `spread_shards_swrr` runs Smooth Weighted Round-Robin weighted by `advertised_slots(w).unwrap_or(w.cpu_cores.max(1)).max(1)` and gives each shard a `prefer:worker=<id>` tag for the selected worker (soft, D7); an explicit `--worker` keeps the hard `require:worker=` pin instead.
- `inject_shard_env` writes `OX_SHARD_INDEX` (`1..=N`) and `OX_SHARD_TOTAL` (`N`) into `TaskSpec::Command` / `TaskSpec::ShellScript`, overriding any conflicting user `--env OX_SHARD_*` entries.

### D3: Rust `--build-once` dataflow (`crates/cli/src/shard.rs`)

1. `validate_build_source` verifies `Cargo.toml` exists in `--build-source` (default `.`).
2. `scan_build_source` walks `--build-source` with `ignore::WalkBuilder`, honors `.gitignore`, skips `.git` and top-level `target/`, builds a clean `TreeManifest` v1 (`TreeManifest::new`), and `upload_build_source` uploads missing blobs once.
3. `normalize_build_once_workers` aligns each `(os, arch)` group to a consistent `tool:cargo-nextest@<ver>` tag (by highest aggregate `slots`), and `plan_build_once_groups` reserves non-colliding archive/config paths per `crates/worker/src/staging.rs`.
4. `execute_build_once` runs one `cargo nextest archive --archive-file <archive_rel>` builder per distinct `(os, arch)` concurrently; any builder error or missing archive output cancels remaining builders via `CancelTask` and aborts before any shard is submitted.
5. `build_shard_task` constructs shard `Task::inputs` with `[TaskInput::tree(".", manifest_id, manifest_len), TaskInput::file(archive_rel, archive.id, archive.size, archive.executable)]` (never `Task::workspace`) and runs `cargo nextest run --archive-file <archive_rel> --workspace-remap . --partition slice:<idx>/<total>` (plus staged `.oxideswarm-nextest.toml` via `--tool-config-file` when `--junit-out` is set).

### D4: Concurrent execution, `--fail-fast`, and JUnit XML merge (`crates/cli/src/shard.rs::junit`)

- `execute_shards` dispatches shards concurrently via `tokio::task::JoinSet` bounded by `Semaphore(32)` handshakes, reacting to `fail_fast` and `watch::Receiver<bool>` cancellation by sending best-effort `CancelTask`.
- `ShardReport` embeds `RunSummary::from_results` parity (`machines`, `waited_ms`, `task_time_sum_ms`, `tasks_line()`, `waited_line()`).
- `--output-dir` downloads each shard's outputs into `<output_dir>/<shard_slug>/` via `ensure_non_symlink_cell_dir` (refusing symlinks). When `--junit-out` is set without `--output-dir`, JUnit XML blobs stream into memory via `download_blob` so the current working directory stays clean.
- `shard::junit` parses `<testsuites>` / `<testsuite>`, handles XML entities and `<![CDATA[...]]>`, aggregates `tests`/`failures`/`errors`/`skipped`/`time`, synthesizes error `<testsuite>` entries for non-completed or malformed-XML shards, rejects all-completed runs with zero JUnit XML files, and writes atomically via `write_junit_atomic` (refusing symlinks).

### D7: Soft worker affinity in the master (`prefer:worker=`)

The SWRR plan is a preference, not a pin: a shard tagged `prefer:worker=<id|name>` is placed on that worker only while it is connected, matches the task's placement and capabilities, and has a free slot for it in the current pass (`Engine::has_eligible_matching_worker`, `crates/master/src/scheduler.rs`). Otherwise the tag is ignored and the task is placed like any other, so a busy, held-back or departed preferred worker never makes a shard wait while another worker is idle. `prefer:` is not a reserved prefix: a user may set the tag on any task and gets the same soft behaviour. A master older than this change ignores the tag, so shards then spread by the master's own ranking.

### D8: Per-shard timeout and whole-run wait budget (`BUG-36`)

- `DEFAULT_SHARD_TIMEOUT_SECS` is raised from `60` s to `300` s (`DEFAULT_BUILD_ONCE_TIMEOUT_SECS` remains `1800` s when `--build-once` or `--workspace` is set). `--timeout-secs` / MCP `timeout_secs` sets only `TaskRequirements::timeout_secs`, enforced by workers per shard (and per builder task in `--build-once`).
- CLI `oxideswarm shard --wait-secs <SECS>` and MCP `shard.wait_secs` (decoupled from `timeout_secs`, no longer an alias) control the client's whole-run wait budget shared across `execute_build_once` and `execute_shards`.
- When `--wait-secs` / `wait_secs` is omitted, `matrix::resolve_run_wait_secs` computes `(builders + shards) * max(1, timeout_secs) + DEFAULT_WAIT_MARGIN_SECS` (`DEFAULT_WAIT_MARGIN_SECS = 5`), so shards queued behind fewer free worker slots do not report `timed_out` before they can run, with zero wire changes.

### D9: Native Cargo `--build-once` mode (`--build-once-mode auto|cargo|nextest`)

Standard Rust machines advertise `tool:cargo` and `tool:rustc` via `HOST_PROBED_TOOLS` without requiring `cargo-nextest` to be installed. D9 adds a native Cargo build-once backend (`crates/cli/src/cargo_build_once.rs`) with zero wire or master store changes (Protocol 10 / Store v4):

- **Backend selection (`--build-once-mode <auto|cargo|nextest>`, MCP `build_once_mode`):** defaults to `auto`, which selects `nextest` for any `(os, arch)` group advertising `tool:cargo-nextest*` and selects `cargo` otherwise. `--build-once-mode` requires `--build-once` (`-32602` in MCP otherwise).
- **Non-cargo shard workers:** in `cargo` mode (and `auto` fallback to `cargo`), `filter_eligible_workers_for_build_once` and `normalize_build_once_workers_with_mode` keep every worker on any `(os, arch)` that has at least one `tool:cargo` builder. Only the builder task requires `tool:cargo`; shard tasks run compiled test executables without needing `cargo` or `rustc` installed.
- **Builder task:** stages an embedded pure-`std` Rust helper (`CARGO_BUILD_ONCE_HELPER_RS`) and a JSON config file (never interpolating user flags into shell strings), compiles the helper with `rustc --edition=2021 --crate-name oxideswarm_bo_helper`, runs `cargo test --no-run --message-format=json`, copies each test binary and the compiled runner into content-addressed output blobs (`TaskResult::outputs`), enumerates tests via `<bin> --list --format terse`, and writes `manifest.json`.
- **Client-side partitioning & minimal blob staging:** the client downloads ONLY `manifest.json` (bounded at `MAX_CARGO_BUILD_ONCE_MANIFEST_BYTES = 16 MiB`, never downloading compiled test binaries), validates every relative path (`validate_blob_path`, no `..`, must match builder outputs), partitions `(binary, test_name)` pairs deterministically round-robin across `1..=N` shards, and attaches ONLY the test binary blobs referenced by each shard's assigned tests via `TaskInput::file(..., executable: true)`.
- **Shard execution & JUnit XML:** each shard executes the staged pure-`std` runner binary (`./runner run <plan.json>`) which sets `CARGO_MANIFEST_DIR` to the crate's staged directory, runs assigned tests via `<bin> --exact <names...>` in chunks of `MAX_TESTS_PER_INVOCATION = 128` (avoiding Windows' 32 KiB command-line limit), handles `#[should_panic]` and `#[ignore]` libtest lines, and writes `oxideswarm-junit.xml` for `shard::junit` merging when `--junit-out` is set.
- **Arg splitting (`split_cargo_build_and_test_args`):** extra trailing arguments after `--` split at an optional second `--` into Cargo build flags (forwarded to `cargo test --no-run`) and libtest flags/filters (`--ignored`, `--include-ignored`, filter terms, `--nocapture`, `--test-threads`, etc.).

## Compatibility

- `crates/master/src/queue.rs` (`TaskView::prefer_worker`) and `crates/master/src/scheduler.rs` (D7) change; `crates/core`, `crates/worker` and `Cargo.toml` do not.
- `PROTOCOL_VERSION_CURRENT == 10`, `PROTOCOL_VERSION_MIN_COMPATIBLE == 9`, `STORE_FORMAT_VERSION == 4`, and `EXTENSION_REGISTRY == &[]` remain invariant.

## Security

- `--count` is capped at `HARD_MAX_SHARDS = 256` and concurrent handshakes at `MAX_CONCURRENT_HANDSHAKES = 32`.
- `ensure_non_symlink_cell_dir` and `junit::write_junit_atomic` refuse symbolic links along output paths.
- `shard::junit` enforces a `64 MiB` XML input cap, `256`-level nesting depth cap, and entity/control-character sanitization.
- MCP `shard` confines `files`, `workspace`, `output_dir`, `build_source`, and `junit_out` within the server working directory without `..` or symlinks.

## Test plan

- Unit tests in `crates/cli/src/shard.rs` (`#[cfg(test)] mod tests`) and `crates/cli/src/mcp.rs` covering SWRR slot spreading, `ListWorkers` filtering, `(os, arch)` grouping, path collision avoidance, `.git`/`target/` exclusion, JUnit XML parsing/merging/error synthesis, symlink refusal, and MCP schema validation (`-32602`).
- Integration tests in `crates/cli/tests/test_ax2_shard.rs` covering `OX_SHARD_INDEX`/`OX_SHARD_TOTAL`, unequal `slots:` spreading, 0-worker fast-fail, partial failure & `--fail-fast` cancellation, `--output-dir` isolation & symlink refusal, `--junit-out` merge, full `--build-once` via `SubprocessCluster`, MCP `shard` stdio execution, and offline CLI refusals.
- Pure-helper tests for the R2/M1 benchmark in `benchmarks/grid/test_bench_shard.py` and dated loopback benchmark record in `benchmarks/grid/results/`.

## Work items

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| AX-2 | Sharded runs, Rust `--build-once`, JUnit XML merge, MCP `shard`, R2/M1 benchmark, and guide | `crates/cli/src/shard.rs`, `crates/cli/src/cli_app/shard.rs`, `crates/cli/src/cli_app.rs`, `crates/cli/src/mcp/shard.rs`, `crates/cli/src/mcp.rs`, `crates/cli/src/lib.rs`, `crates/cli/tests/test_ax2_shard.rs`, `benchmarks/grid/bench_shard_r2_m1.py`, `benchmarks/grid/test_bench_shard.py`, `docs/guides/sharded-runs.md`, `docs/design/0103-ax2-sharded-runs.md` | Unit, integration, hygiene, and R2/M1 loopback benchmark checks pass | Implemented |

## Status log

- 2026-11-22: Implemented `oxideswarm shard`, MCP `shard`, `shard::junit`, `--build-once`, `test_ax2_shard.rs`, R2/M1 loopback benchmark, and `docs/guides/sharded-runs.md`.
- 2026-11-22: Review fix: `prefer:worker=` is soft in the master (D7); before, shards waited for a saturated preferred worker while others sat idle, and this record wrongly said the master was unchanged.
- 2026-11-22: Recorded single-host loopback Spike R2 (`51.26 %` savings across 3 workers, clearing the `30 %` stop rule) and Measure M1 (`0.5061x` median, `0.466x` min across 725 unit tests on Apple M5 loopback) in `benchmarks/grid/results/2026-11-22-r2-m1-macos-arm64-apple-m5.json` (`benchmarks/grid/bench_shard_r2_m1.py`).
- 2026-11-26: Amended (`BUG-36`): raised `DEFAULT_SHARD_TIMEOUT_SECS` from `60` s to `300` s and added `--wait-secs` (and decoupled MCP `shard.wait_secs`) with a whole-run budget defaulting to `tasks * timeout_secs + 5` shared across `--build-once` builders and shards.
- 2026-12-04: Amended (D9, `AX-2` native Cargo build-once): added `crates/cli/src/cargo_build_once.rs`, `--build-once-mode auto|cargo|nextest` (and MCP `shard.build_once_mode`), pure-`std` builder/runner helper shipping compiled test binaries as content-addressed `Task::inputs` blobs without `cargo-nextest` (or `cargo` on shard workers), extracted `crates/cli/src/shard/junit.rs`, and added real multi-crate loopback integration tests (`crates/cli/tests/test_ax2_cargo_build_once.rs`).
- 2026-12-24: Measure M1 with `--build-once` on two physical machines (Mac and Windows PC, unit tests of `rusty_grid_core`): 89.50 s on both against 38.69 s on the Mac alone, ratio 2.31 (`benchmarks/grid/results/2026-12-24-m1-build-once-macos-windows.json`). The guide gained "When not to shard".
