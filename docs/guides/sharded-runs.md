# Run sharded tests across workers

## Goal

Split a test suite across `N` OxideSwarm workers with `oxideswarm shard`, injecting `OX_SHARD_INDEX` and `OX_SHARD_TOTAL` and optionally compiling Rust suites once per `(os, arch)` via `--build-once`.

## When not to shard

Sharding helps when running the tests takes much longer than building them. Run the suite on your fastest
machine instead when:

- **The suite is short.** Every run has a build before the first shard starts.
- **The workers have different operating systems.** `--build-once` builds once per system and waits for the
  slowest build. Use `submit --matrix` if the aim is to test on each system, not to save time.
- **One machine is much faster than the others.**

A recorded case has all three: the unit tests of one small Rust crate took 38.7 s on a Mac alone and 89.5 s
on the Mac and a slower Windows PC together, 2.3 times as long
([record](../../benchmarks/grid/README.md#recorded-so-far-m1)). Time your own suite on one machine first.

## Prerequisites

- A running master and one or more connected workers ([two-machine-cluster.md](two-machine-cluster.md)); set `--max-concurrency <SLOTS>` on each worker so `slots:<n>` reflects how many parallel shards that machine should take.
- The `oxideswarm` CLI and cluster secret (`~/.oxideswarm/cluster.secret` or `%USERPROFILE%\.oxideswarm\cluster.secret`).
- For Rust `--build-once`, at least one worker per target `(os, arch)` with standard `cargo` and `rustc` installed (native Cargo mode requires no `cargo-nextest` and shard workers on that `(os, arch)` do not even need `cargo` installed; install `cargo-nextest` on workers only if you want `--build-once-mode nextest`), and a Cargo project containing `Cargo.toml`.
- Flag and environment-variable summaries are in [docs/reference.md](../reference.md).

## Steps

### 1. Understand `OX_SHARD_INDEX` and `OX_SHARD_TOTAL`

`oxideswarm shard --count <N>` injects two environment variables into every shard task (`TaskSpec::Command` and `TaskSpec::ShellScript`), overriding any conflicting `--env` values:

- `OX_SHARD_INDEX`: 1-based shard number from `1` to `N` (`1..=OX_SHARD_TOTAL`), matching `cargo nextest`, `jest`, and `pytest-split` directly.
- `OX_SHARD_TOTAL`: total shard count `N`.

For 0-based tools (`0..N-1`), compute `IDX0=$((OX_SHARD_INDEX - 1))` inside a `--shell` task or wrapper script. Note that without `--shell`, command arguments after `--` are passed directly to the process without shell variable expansion. On **Windows `--isolation fs`** workers, `--shell` invokes POSIX `sh` (which sits outside AppContainer read paths); omit `--shell` and invoke direct executables (`python`, `node`, `cargo`) or `cmd.exe /c` (expanding `%OX_SHARD_INDEX%` and `%OX_SHARD_TOTAL%`) instead.

### 2. Rust build-once (`--build-once` with native `cargo` or `cargo-nextest`)

On the client machine, inside a Cargo workspace root:

```bash
./target/release/oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --count 3 \
  --build-once \
  --junit-out target/shard-junit.xml
```

Use `--build-once-mode <auto|cargo|nextest>` to choose the backend (default: `auto`):

- **`auto` (default):** uses `cargo-nextest` when eligible workers on an `(os, arch)` advertise `tool:cargo-nextest*`, and automatically falls back to native `cargo` build-once when workers advertise only `tool:cargo`.
- **`cargo` (native Cargo, zero extra tools):**
  1. `oxideswarm shard` checks `ListWorkers` upfront, keeps all workers on every `(os, arch)` that has at least one `tool:cargo` builder, and uploads `--build-source` (default `.`, `.gitignore`-filtered, skipping `.git` and top-level `target/`) once as a `TreeManifest`.
  2. One builder task per `(os, arch)` runs `cargo test --no-run --message-format=json` (plus any build flags passed after `--` before a second `--`), enumerates tests via `<test-bin> --list --format terse`, and returns ONLY the compiled test executables, a pure-`std` runner binary, and `manifest.json` as content-addressed `BlobFile`s. The client downloads only `manifest.json` (never the binaries).
  3. The client partitions the enumerated tests deterministically round-robin across `N` shards, attaches ONLY the compiled test binaries needed by each shard via `Task::inputs` (never `Task::workspace`), preserves `CARGO_MANIFEST_DIR`, and executes shards on any worker matching `(os, arch)` (even workers without `cargo`).
  4. Extra Cargo build flags and libtest filters can be passed after `--` separated by a second `--`, for example:

```bash
./target/release/oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --count 4 \
  --build-once \
  --build-once-mode cargo \
  --junit-out target/shard-junit.xml \
  -- -p my-crate -- integration_
```

- **`nextest` (`cargo-nextest` archive):**
  1. One builder task per `(os, arch)` runs `cargo nextest archive --archive-file <ARCHIVE>` and returns the archive `BlobFile` in `TaskResult::outputs`.
  2. Each shard receives the source tree and archive `BlobFile` via `Task::inputs` (`OXIDESWARM_BUILD_ONCE_ARCHIVE`), runs `cargo nextest run --archive-file <ARCHIVE> --workspace-remap . --partition slice:<M>/<N>`, and merges the per-shard JUnit XML into `target/shard-junit.xml`.

In both modes, if any builder fails, remaining builders are cancelled and no shard tasks are submitted.

To run `cargo nextest` without `--build-once` (for example, inside an existing image or custom command):

On the client machine:

```bash
./target/release/oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --count 3 \
  --require-tool cargo \
  --input .:. \
  --shell \
  -- 'cargo nextest run --partition slice:$OX_SHARD_INDEX/$OX_SHARD_TOTAL'
```

### 3. Python with `pytest`

With `pytest-split` installed in the worker environment (1-based `--group` matches `OX_SHARD_INDEX` directly):

On the client machine:

```bash
./target/release/oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --count 4 \
  --input .:. \
  --junit-out reports/pytest-junit.xml \
  --shell \
  -- 'pytest --splits "$OX_SHARD_TOTAL" --group "$OX_SHARD_INDEX" --junitxml=junit.xml'
```

Without plugins (stdlib-only 0-based modulo fallback over `pytest --collect-only -q`):

On the client machine:

```bash
./target/release/oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --count 4 \
  --input .:. \
  --junit-out reports/pytest-junit.xml \
  --shell \
  -- 'IDX0=$((OX_SHARD_INDEX - 1))
TESTS=$(pytest --collect-only -q | grep "::" | awk -v i="$IDX0" -v n="$OX_SHARD_TOTAL" "NR % n == i")
[ -z "$TESTS" ] && exit 0
pytest --junitxml=junit.xml $TESTS'
```

### 4. JavaScript and TypeScript with `jest`

`jest --shard=<M>/<N>` uses 1-based indices matching `OX_SHARD_INDEX` / `OX_SHARD_TOTAL`:

On the client machine:

```bash
./target/release/oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --count 3 \
  --input .:. \
  --shell \
  -- 'npx jest --shard="$OX_SHARD_INDEX/$OX_SHARD_TOTAL"'
```

### 5. Go with `go test`

Partition Go package paths using 0-based modulo `IDX0=$((OX_SHARD_INDEX - 1))`:

On the client machine:

```bash
./target/release/oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --count 3 \
  --input .:. \
  --shell \
  -- 'IDX0=$((OX_SHARD_INDEX - 1))
PKGS=$(go list ./... | awk -v i="$IDX0" -v n="$OX_SHARD_TOTAL" "(NR - 1) % n == i")
[ -z "$PKGS" ] && exit 0
go test $PKGS'
```

### 6. Slot-aware spreading, `--fail-fast`, and `--output-dir`

- **Slot-aware spreading**: `oxideswarm shard` weights Smooth Weighted Round-Robin by each worker's advertised `slots:<n>` (`worker --max-concurrency <n>`, falling back to `cpu_cores`) and pins each shard to its selected worker so heavy nodes receive proportionally more shards.
- **Fail fast**: Pass `--fail-fast` to send best-effort `CancelTask` to remaining in-flight shards as soon as any shard fails, times out, or errors.
- **Per-shard outputs and JUnit merging**: Pass `--output-dir <DIR>` with `--output <PATTERN>` to save each shard's files under `<DIR>/shard-01/`, `<DIR>/shard-02/`, and so on. Pre-existing symbolic links at shard output directories are refused. Passing `--junit-out <FILE>` collects JUnit XML files matching `--junit-glob` (default `**/junit*.xml`, `DEFAULT_JUNIT_GLOB` in `crates/cli/src/shard.rs`) from every shard and writes a single merged report.

### 7. Practical notes for large Rust workspaces (`FLAG-1` lessons)

When running `--build-once --build-once-mode cargo` against a multi-crate workspace (measured on OxideSwarm itself across an Apple M5 Mac and a 20-core Windows 11 PC):

- **Pre-warm Cargo caches and pass `--locked --offline`**: Warm each builder worker's crate cache once (`cargo fetch --locked`), then pass `-- --workspace --lib --locked --offline` so builder tasks never stall on network fetches inside ephemeral sandboxes.
- **Expect 100% source deduplication on repeats, cold Cargo builds until `CACHE-1`**: On repeated runs against the same checkout (`944` files / `33.9 MiB`), the content-addressed blob store drops source upload to `0 B` (`942/942` cache hits) and deduplicates identical compiled runners. Without action-level build caching (`CACHE-1`, protocol 11), each builder still compiles inside a fresh sandbox target directory (`~71 s` debug / `~418 s` release on Apple M5; `~113 s` / `~615 s` on Windows MSVC), while sharded test execution scales immediately (`1,764` workspace unit tests dropped from `66.8 s` locally on Mac M5 to `34.1 s` parallel across 2 machines, `~2×` faster).
- **Prefer homogeneous `(os, arch)` worker pools for total wall-time speedup**: `--build-once` runs one builder per distinct `(os, arch)` group and waits for all groups before fanning out shards. Grouping 2+ workers of the same `(os, arch)` amortizes one build across multiple shard runners instead of gating on the slowest OS toolchain.
- **Write relocatable tests (avoid compile-time `env!("CARGO_MANIFEST_DIR")`)**: Rust expands `env!("CARGO_MANIFEST_DIR")` at *compile time* to the ephemeral builder sandbox path, which no longer exists when a shard runs in a different sandbox or on another worker. Read runtime `std::env::var("CARGO_MANIFEST_DIR")` (which the `--build-once` runner sets to the shard sandbox crate directory) or relative paths from `current_dir()` instead.
- **Size the master blob store for debug test binaries**: Workspace debug + release test binaries can reach `>100 MiB` per binary (`~1.75 GiB` across 4 full-workspace cross-OS runs); the default `4 GiB` master blob store accommodates multiple runs with zero evictions.

## Verify

On the client machine (macOS or Linux workers), run a 3-shard shell check against connected workers:

```bash
./target/release/oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --count 3 \
  --shell \
  -- 'printf "shard %s of %s\n" "$OX_SHARD_INDEX" "$OX_SHARD_TOTAL"'
```

On the client machine targeting Windows workers (including `--isolation fs` AppContainer workers), run via `cmd.exe /c` without `--shell`:

```powershell
.\target\release\oxideswarm.exe shard `
  --master <MASTER_IP>:8088 `
  --count 3 `
  -- cmd.exe /c 'echo shard %OX_SHARD_INDEX% of %OX_SHARD_TOTAL%'
```

Expected output:

```text
Shards: 3 completed, 0 failed (3 total)
  [1/3] shard-01 -> completed (worker ..., exit 0, ...ms)
      stdout: shard 1 of 3
  [2/3] shard-02 -> completed (worker ..., exit 0, ...ms)
      stdout: shard 2 of 3
  [3/3] shard-03 -> completed (worker ..., exit 0, ...ms)
      stdout: shard 3 of 3
Tasks: 3 finished, 0 failed, on ... machines
Waited: ... s    Sum of task times: ... s
```

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `no connected workers match shard placement` | `ListWorkers` pre-flight found zero eligible workers | Check `oxideswarm workers --json` and adjust `--os`, `--arch`, `--require-tag`, `--require-tool`, or `--cores` |
| `$OX_SHARD_INDEX` prints literally | `--shell` was omitted, so the client or child process did not expand shell variables | Add `--shell` (or `--type shell`) on macOS/Linux workers, or pass `-- cmd.exe /c "... %OX_SHARD_INDEX% ..."` on Windows workers |
| `Cannot run '...\sh.exe' with --isolation fs` | `--shell` invokes POSIX `sh`, which lies outside Windows AppContainer read paths | Omit `--shell` on Windows `--isolation fs` workers and invoke the test runner directly or via `-- cmd.exe /c` |
| `--workspace cannot be combined with --build-once` | `Task::workspace` forbids `Task::inputs` and serializes onto one worker | Remove `--workspace` when using `--build-once` or multi-worker `--input` sharding |
| `all shard(s) completed without producing any JUnit XML files` | `--junit-out` was set but shards did not write files matching `--junit-glob` | Pass `--junit-glob <PATTERN>` matching your runner's JUnit output path |
| `cell output directory '...' is a symbolic link` | A symlink already exists under `--output-dir` or `--junit-out` | Remove the symlink or choose a clean non-symlink directory |
| Rust `--build-once` test fails with `No such file or directory` pointing at an old builder sandbox path | The test used compile-time `env!("CARGO_MANIFEST_DIR")`, which baked the ephemeral builder sandbox path into the binary | Replace `env!("CARGO_MANIFEST_DIR")` with runtime `std::env::var("CARGO_MANIFEST_DIR")` (or relative paths from `current_dir()`) so tests resolve inside each shard sandbox |
