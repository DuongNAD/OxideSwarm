# Rust workspace build-once on the grid

## Goal

Compile a multi-crate Cargo workspace once per `(os, arch)` with `oxideswarm shard --build-once` (`AX-2`), distribute only the compiled test executables and a pure-`std` shard runner via content-addressed blobs, fan out the enumerated test cases across every matching worker (including workers without `cargo` installed) under `--isolation fs`, and merge every shard's results into a single JUnit XML report.

A second machine does not always save time: read [When not to shard](sharded-runs.md#when-not-to-shard) first.

When to use this guide versus the companion guides:

- Use **this guide (`oxideswarm shard --build-once`)** when you want to compile a Cargo workspace once per target `(os, arch)` and run its tests in parallel across multiple workers without recompiling on every shard or installing `cargo` on test-runner nodes.
- Use [offload-cargo-test.md](offload-cargo-test.md) (`oxideswarm submit --workspace`) when you want a single worker to keep a persistent `target/` directory for incremental Cargo builds. (`--build-once` cannot be combined with `--workspace`, because `workloads.rs` forbids combining `Task::workspace` with `Task::inputs`.)
- Use [sharded-runs.md](sharded-runs.md) for non-Rust test frameworks (`pytest`, `jest`, `go test`) and general `OX_SHARD_INDEX` / `OX_SHARD_TOTAL` sharding.

## Prerequisites

- An OxideSwarm `0.4.8` or later master and one or more connected workers authenticated with `--secret-file` (see [two-machine-cluster.md](two-machine-cluster.md) and [reference.md](../reference.md#complete-flag-reference); never use `--insecure`).
- At least one worker per target `(os, arch)` with standard `cargo` and `rustc` on `PATH` (advertised automatically as `tool:cargo` and `tool:rustc`). Additional shard workers on the same `(os, arch)` do **not** need `cargo` or `rustc` installed: native `--build-once-mode cargo` executes the pre-built test binaries directly.
- Install `cargo-nextest` on workers only if you want `--build-once-mode nextest` (or want `--build-once-mode auto` to pick `nextest` automatically when workers advertise `tool:cargo-nextest*`).
- A local Cargo workspace containing `Cargo.toml` (with `.gitignore` excluding `/target` so build artifacts are not scanned as source inputs).
- **Isolation note (`--isolation fs`):**
  - On macOS Seatbelt (`crates/worker/src/isolation/macos.rs::profile`), `--isolation fs` confines writes to the task sandbox while granting read-only access to `RUSTUP_HOME`, `CARGO_HOME` (with `credentials` and `credentials.toml` denied), and standard system/Homebrew toolchains.
  - On Linux Landlock (`crates/worker/src/isolation/linux.rs`) and Windows AppContainer (`crates/worker/src/isolation/windows/mod.rs`), `--isolation fs` likewise keeps toolchain binaries readable while confining writes to the task sandbox. If your Cargo project depends on crates.io packages not already cached in the builder's `CARGO_HOME`, run under `--isolation fs` (not `--isolation fs+net`) or vendor dependencies in the workspace.
- You can practice on a single macOS machine by pointing `--master` at `127.0.0.1:<PORT>`, setting `--discovery-port 0` on the master, and starting two workers with distinct `--name` values, `--no-portal`, and separate mode-`700` `--sandbox-base-dir` paths.

## Steps

### 1. Start a builder worker and a cargo-less runner worker under `--isolation fs`

Start at least one worker with `cargo` and `rustc` on `PATH` (`mac-builder`), and optionally a second worker on the same `(os, arch)` without `cargo` on `PATH` (`mac-runner`) to verify that only one worker compiles the workspace while both execute shards.

On the builder machine (`mac-builder`, bash):

```bash
oxideswarm worker \
  --master <MASTER_IP>:8088 \
  --name mac-builder \
  --isolation fs \
  --max-concurrency 2 \
  --sandbox-base-dir /tmp/oxideswarm-builder \
  --secret-file ~/.oxideswarm/cluster.secret
```

On the runner-only machine (`mac-runner`, pass `--no-portal` if sharing one host; `PATH=/usr/bin:/bin` omits `cargo` and `rustc`, bash):

```bash
env -u CARGO_HOME -u RUSTUP_HOME PATH="/usr/bin:/bin" \
  oxideswarm worker \
    --master <MASTER_IP>:8088 \
    --name mac-runner \
    --isolation fs \
    --max-concurrency 2 \
    --no-portal \
    --sandbox-base-dir /tmp/oxideswarm-runner \
    --secret-file ~/.oxideswarm/cluster.secret
```

Confirm that `mac-builder` advertises `tool:cargo`, `tool:rustc`, `iso:fs`, and `slots:2`, while `mac-runner` advertises `iso:fs` and `slots:2` with no `tool:cargo`.

On the client machine (bash):

```bash
oxideswarm workers \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --json
```

### 2. Run a full Cargo workspace build-once across 4 shards

From the root of a Cargo workspace (with `.gitignore` listing `/target`), run `oxideswarm shard --build-once`. Pass Cargo build arguments after `--`; if you also want to filter tests via libtest, add a second `--` followed by the test filter (Step 3).

On the client machine (bash):

```bash
oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --count 4 \
  --build-once \
  --build-once-mode cargo \
  --require-isolation fs \
  --junit-out target/shard-junit.xml \
  -- --workspace
```

What happens under the hood (`crates/cli/src/shard.rs`, `crates/cli/src/cargo_build_once.rs`):

1. **Source scan and upload once:** `scan_build_source` walks `--build-source` (default `.`), respects `.gitignore` (skipping `.git/` and top-level `target/`), hashes every regular file with BLAKE3, and uploads only blobs the master does not already hold.
2. **One builder task per `(os, arch)`:** `oxideswarm shard` schedules one builder task onto a connected worker advertising `tool:cargo` on each eligible `(os, arch)`. The builder runs `cargo test --no-run --message-format=json --workspace`, compiles a tiny pure-`std` shard runner helper (`CARGO_BUILD_ONCE_HELPER_RS`), enumerates tests via `<test-bin> --list --format terse`, and uploads only the compiled test executables, the runner binary, and `manifest.json` to the master's blob store.
3. **Manifest-only client download and deterministic sharding:** The client downloads only `manifest.json` (never the compiled binaries), partitions the enumerated tests deterministically round-robin across the `4` shards, attaches the source tree plus ONLY the test binaries needed by each shard via `Task::inputs`, and spreads shards across both `mac-builder` and `mac-runner` weighted by `slots:<n>`.
4. **Merged JUnit XML:** Each shard writes its JUnit XML result, and the client merges all shards into `target/shard-junit.xml` (`crates/cli/src/shard/junit.rs`).

> **Fixture note (`CARGO_MANIFEST_DIR`):** Because each shard runs in its own sandbox (potentially on a different machine from the builder), read runtime test fixtures via **`std::env::var("CARGO_MANIFEST_DIR")`** (which the `--build-once` runner remaps to `<shard-sandbox>/<crate-rel-dir>`) or embed them at compile time with `include_str!` / `include_bytes!`. Do **not** use the compile-time `env!("CARGO_MANIFEST_DIR")` macro to open files on disk, because that bakes the builder's temporary sandbox path into the binary. Do **not** re-pass workspace files with `--input` when they are already inside `--build-source`, or the builder's input staging will reject the duplicate path.

### 3. Pass Cargo build flags and libtest filters with `--json`

Arguments after the first `--` are passed to `cargo test --no-run`, and arguments after a second `--` are forwarded as libtest filters during test enumeration and execution. Re-running on an unchanged workspace reuses every source blob already cached on the master (`sent 0 of 11 blobs (0 B), 11 already on the master`).

On the client machine (bash):

```bash
oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --count 2 \
  --build-once \
  --build-once-mode cargo \
  --require-isolation fs \
  --json \
  -- --workspace -- math_
```

To target a single crate instead of the whole workspace, replace `--workspace` with `-p <crate-name>`, for example `-- -p demo-engine -- integration_`.

### 4. Stop sibling shards early on failure with `--fail-fast`

Add `--fail-fast` so that as soon as any test fails in one shard, `oxideswarm shard` cancels all remaining in-flight shards, exits with the failing shard's non-zero status code (`101` for a Rust test panic), and still writes the partial JUnit XML report with the failure details.

On the client machine (bash):

```bash
oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --count 4 \
  --build-once \
  --build-once-mode cargo \
  --require-isolation fs \
  --fail-fast \
  --junit-out target/shard-fail-junit.xml \
  -- --workspace
```

### 5. Run Rust build-once over MCP

When a coding agent is connected to `oxideswarm mcp` ([mcp-client-setup.md](mcp-client-setup.md)), call the `shard` tool (`crates/cli/src/mcp/shard.rs`) with `build_once: true` and `build_once_mode: "cargo"` (or `"auto"` / `"nextest"`):

```json
{
  "name": "shard",
  "arguments": {
    "count": 4,
    "build_once": true,
    "build_once_mode": "cargo",
    "isolation": "fs",
    "fail_fast": true,
    "junit_out": "target/shard-junit.xml",
    "args": ["--workspace"]
  }
}
```

## Verify

Inspect the merged JUnit XML produced in Step 2 to confirm every test across all workspace crates ran once with zero failures or errors:

On the client machine (bash):

```bash
python3 - target/shard-junit.xml <<'PY'
import sys, xml.etree.ElementTree as ET
root = ET.parse(sys.argv[1]).getroot()
print("root:", root.tag, root.attrib)
for suite in root.findall(".//testsuite"):
    print(" ", suite.attrib)
PY
```

Expected output (for the 3-crate, 18-test workspace in the recorded run below):

```text
root: testsuites {'name': 'oxideswarm-shard', 'tests': '18', 'failures': '0', 'errors': '0', 'skipped': '0', 'time': '...'}
  {'name': 'cargo.shard.1', 'tests': '5', 'failures': '0', 'errors': '0', 'skipped': '0', 'time': '...'}
  {'name': 'cargo.shard.2', 'tests': '5', 'failures': '0', 'errors': '0', 'skipped': '0', 'time': '...'}
  {'name': 'cargo.shard.3', 'tests': '4', 'failures': '0', 'errors': '0', 'skipped': '0', 'time': '...'}
  {'name': 'cargo.shard.4', 'tests': '4', 'failures': '0', 'errors': '0', 'skipped': '0', 'time': '...'}
```

### Recorded run

Run on `2026-12-05` (`11:45 UTC`) on macOS Apple Silicon using an isolated loopback cluster (`127.0.0.1`, ephemeral grid and dashboard ports, `--discovery-port 0`, `--blob-dir`, `--secret-file`, private `OXIDESWARM_HOME`, no `--insecure`):

| Field | Value |
|---|---|
| Host hardware and OS | MacBook Air, Apple M5 (10 CPU cores, 32 GB RAM), macOS `27.2.1` (`Darwin 27.2.0`, `aarch64`) |
| Rust toolchain | `rustc 1.96.0 (ac68faa20 2026-05-25)`, `cargo 1.96.0 (30a34c682 2026-05-25)` |
| Release / binary | `rusty-grid 0.4.7` release binary built from `AX-2` (`mac/ax2-cargo-build-once` @ `e9c682ba`, merged in `#584` @ `36e5efc5`) |
| Workers | `mac-builder` (`os:macos`, `arch:aarch64`, `slots:2`, `iso:fs`, `tool:cargo`, `tool:rustc`, `tool:git`, `tool:python`) and `mac-runner` (`os:macos`, `arch:aarch64`, `slots:2`, `iso:fs`, `tool:git`, `tool:python` — no `tool:cargo` or `tool:rustc`) |
| Sample Cargo workspace | 3 offline crates (`demo-math`, `demo-engine` with unit + `tests/integration_pipeline.rs`, `demo-app` with `fixtures/sample.txt` read via `std::env::var("CARGO_MANIFEST_DIR")` and `include_str!`), 10 source files (`2.9 KiB`), 4 compiled test binaries, 18 tests |

| Scenario | Command focus | Client exit | Wall clock | Builder time | Shard execution | Result |
|---|---|---|---|---|---|---|
| Full workspace cold (`--count 4`) | `--build-once --build-once-mode cargo --require-isolation fs --junit-out ... -- --workspace` | `0` | `2.75 s` (`2.669 s` waited) | `1,908 ms` (`mac-builder`) | `shard-01` `592 ms` (`mac-builder`), `shard-02` `494 ms` (`mac-runner`), `shard-03` `592 ms` (`mac-builder`), `shard-04` `491 ms` (`mac-runner`); sum `2.169 s` | Sent `11 of 11` source blobs (`3.6 KiB`); built `4` test binaries / `18` tests once; all `18/18` tests passed across both workers (including cargo-less `mac-runner` reading `CARGO_MANIFEST_DIR/fixtures/sample.txt`); merged JUnit XML `18 tests, 0 failures, 0 errors, 0 skipped` (`5+5+4+4`) |
| Filtered warm re-run (`--count 2 --json`) | `--build-once --build-once-mode cargo --require-isolation fs --json -- --workspace -- math_` | `0` | `2.47 s` | `2,050 ms` (`mac-builder`, `manifest.json` `1,240 B`) | 2 shards across `mac-builder` + `mac-runner` (`exit 0` each) | `sent 0 of 11 blobs (0 B), 11 already on the master` (100% BLAKE3 source cache hit); `test_binaries_count: 4`, `total_tests: 6` |
| Deliberate failure (`--count 4 --fail-fast`) | Added failing `engine_deliberate_failure` (`19` tests total) with `--fail-fast` | `101` | `2.547 s` waited | `1,861 ms` (`mac-builder`) | `shard-03` failed on `mac-builder` (`exit 101`, `565 ms`); `shard-01`, `shard-02`, `shard-04` cancelled cleanly (`cancelled by client`) | Incremental delta uploaded `2 of 11` blobs (`1.4 KiB`, `9` already cached); merged JUnit XML recorded `8 tests, 1 failures, 3 errors, 0 skipped` |

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `--workspace cannot be combined with --build-once` | OxideSwarm `--workspace` (persistent worker directory) and `--build-once` (`Task::inputs` blob distribution) are mutually exclusive (`crates/cli/src/cli_app/shard.rs`) | Omit `--workspace` when using `oxideswarm shard --build-once` (Cargo workspaces work out of the box via `--build-source`, default `.`), or use [offload-cargo-test.md](offload-cargo-test.md) for single-worker persistent `target/` reuse. |
| A test fails on a shard with `No such file or directory` when opening a fixture | The test used the compile-time `env!("CARGO_MANIFEST_DIR")` macro (which baked the builder's temporary sandbox path) instead of the runtime environment variable | Switch the test to `std::env::var("CARGO_MANIFEST_DIR")` (remapped per shard by the `--build-once` runner) or `include_str!` / `include_bytes!`. |
| `input '...' collides with another input or a file the task already has` | You passed `--input` for a file or directory that is already inside `--build-source` (default `.`) | Remove the redundant `--input`: `--build-once` already stages the `.gitignore`-filtered source tree on both the builder and every shard. |
| `no connected worker matches` or missing `tool:cargo` builder | No connected worker on the target `(os, arch)` advertises `tool:cargo` (or `--require-isolation fs`) | Run `oxideswarm workers --json` and verify at least one worker on each target `(os, arch)` has `cargo` on `PATH` and matches your `--require-isolation` / `--os` / `--arch` filters. |
| `--build-once-mode nextest` fails because no worker advertises `cargo-nextest` | `cargo-nextest` is not installed on the target workers | Use `--build-once-mode cargo` (or default `auto`, which falls back to native Cargo automatically without needing `cargo-nextest`). |
| Builder fails to download crates.io dependencies under `--isolation fs+net` | `--isolation fs+net` blocks all outbound network access | Run under `--isolation fs` if the builder needs network access to crates.io, or pre-vendor dependencies in your Cargo workspace (`cargo vendor`). |
