# Offload cargo test to another machine

## Goal

A client or MCP coding agent syncs a local Rust checkout into a persistent named workspace on a remote worker (`--workspaces`, [design 0039](../design/0039-agent-workspaces.md)) and runs `cargo test -p rusty_grid_core --lib`, reusing the remote `target/` directory on the second run.

## Prerequisites

- OxideSwarm `v0.4.10` installed on both machines via `scripts/install.sh` (macOS/Linux) or `scripts/install.ps1` (Windows) and on `PATH` ([two-machine-cluster.md](two-machine-cluster.md)), with `oxideswarm doctor` passing.
- On the worker machine: the Rust toolchain (`cargo` and `rustc` in `PATH`, probed at worker start-up as `tool:cargo` and `tool:rustc` in `crates/core/src/capabilities.rs`) and free disk space under the workspace store (`--workspace-root`, default `~/Library/Caches/oxideswarm/workspaces` on macOS, `$XDG_CACHE_HOME/oxideswarm/workspaces` or `~/.cache/oxideswarm/workspaces` on Linux, and `%LOCALAPPDATA%\oxideswarm\workspaces` on Windows; `20480` MiB per workspace by default).
- On the client machine: the repository checkout to test (even at a commit the worker machine does not have) and the cluster secret (`~/.oxideswarm/cluster.secret` or `%USERPROFILE%\.oxideswarm\cluster.secret`).
- For MCP offload: `oxideswarm mcp` configured in Claude Code, Codex, or Cursor ([mcp-client-setup.md](mcp-client-setup.md)).

## Steps

### 0. Install OxideSwarm (`v0.4.10`) if not already on `PATH`

On macOS or Linux:

```bash
curl -fsSLO https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.sh
bash install.sh --version 0.4.10
export PATH="$HOME/.local/bin:$PATH"
```

On Windows (PowerShell):

```powershell
Invoke-WebRequest -UseBasicParsing -Uri https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.ps1 -OutFile install.ps1
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Version 0.4.10
$env:PATH = "$env:LOCALAPPDATA\OxideSwarm\bin;$env:PATH"
```

### 1. Start the worker with persistent workspaces enabled

Workers keep persistent workspaces disabled by default (`crates/worker/src/client.rs`). Pass `--workspaces` (or set `RUSTY_GRID_WORKSPACES=1` or `workspaces = true` under `[worker]` in `rusty-grid.toml`; full flag and variable tables are in [docs/reference.md](../reference.md#oxideswarm-worker-flags)) so the worker opens `WorkspaceStore` (`crates/worker/src/workspace.rs`) and advertises `ProtocolCapabilities::WORKSPACES`.

On a macOS or Linux worker machine:

```bash
oxideswarm worker --master <MASTER_IP>:8088 --workspaces --isolation fs
```

On a Windows worker machine (PowerShell):

```powershell
oxideswarm worker --master <MASTER_IP>:8088 --workspaces --isolation fs
```

`--isolation fs` ([design 0033](../design/0033-os-level-task-isolation.md)) confines each workspace task to `<workspace_root>/<WORKSPACE>/tree` and `<workspace_root>/<WORKSPACE>/tmp` while granting read-only access to the host's `RUSTUP_HOME` and `CARGO_HOME` (`$CARGO_HOME/credentials.toml` is denied).

### 2. Check that the worker advertises workspaces and cargo

On the client machine:

```bash
oxideswarm workers --master <MASTER_IP>:8088 --json
```

Expected: the remote worker's `tags` include `state:connected`, `feat:workspaces` and `tool:cargo` (the plain `workers` listing shows the worker and its link, but not its tags).

### 3. Offload cargo test from the command line

On the client machine (from the root of the repository checkout):

```bash
oxideswarm submit \
  --master <MASTER_IP>:8088 \
  --workspace oxideswarm-dev \
  --require-tool cargo \
  --wait \
  -- cargo test -p rusty_grid_core --lib
```

What happens on this first (cold) run:

1. `scan_workspace_source` (`crates/cli/src/blobs.rs`) walks the current directory (`.` by default, or `--sync <DIR>`), applies `.gitignore`, `.ignore`, and `.git/info/exclude` inside the root, skips `.git/` and ignored directories such as `target/`, and hashes regular files with BLAKE3.
2. `upload_inputs` (`crates/cli/src/blobs.rs`) asks the master which file blobs are missing and uploads only the new blobs (up to 8 blobs and 16 requests in flight).
3. `Engine::place` (`crates/master/src/scheduler.rs`) routes the task to a connected worker with `WORKSPACES` and `tool:cargo`, preferring the worker that last ran `oxideswarm-dev` (`TaskQueue` in `crates/master/src/queue.rs`), and allows at most one active task per workspace name at a time.
4. `WorkspaceGuard::sync` (`crates/worker/src/workspace.rs`) writes new or changed files, relative in-tree symbolic links, and empty directories, and removes any previously tracked entries that were deleted locally in `<workspace_root>/oxideswarm-dev/tree`, while leaving untracked build outputs such as `target/` untouched.
5. `TaskRunner` (`crates/worker/src/runner.rs`) runs `cargo test -p rusty_grid_core --lib` in `<workspace_root>/oxideswarm-dev/tree` with `CARGO_TARGET_DIR=<workspace_root>/oxideswarm-dev/tree/target` and a default timeout of `1800` s (`--timeout-secs`).

Expected output on the first (cold) run:

- Standard error prints the blob upload summary and Cargo's compilation output:

```text
Workspace 'oxideswarm-dev': <N> files (<SIZE>); sent <M> of <M> blobs (<SIZE>), 0 already on the master
Stderr:
   Compiling ...
   Compiling rusty_grid_core v0.4.10 (...)
    Finished `test` profile [unoptimized + debuginfo] target(s) in <S>s
     Running unittests src/lib.rs (target/debug/deps/rusty_grid_core-...)
```

- Standard output prints the task summary and Cargo's test summary:

```text
Task <TASK_ID> completed successfully.
Worker: <WORKER_NAME> (<WORKER_UUID>)
Exit Code: 0
Execution Time: <COLD_MS>ms
Tasks: 1 finished, 0 failed, on 1 machines
Waited: <WAIT_S> s    Sum of task times: <TASK_S> s
Stdout:
running <K> tests
...
test result: ok. <K> passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in <S>s
```

When you edit or delete a tracked source file locally and run the same command again, only changed blobs are uploaded (`sent <CHANGED> of <M> blobs`), deleted tracked files are removed from `<workspace_root>/oxideswarm-dev/tree`, and `<workspace_root>/oxideswarm-dev/tree/target` is preserved for incremental compilation.

To run another command in the same remote workspace without scanning or syncing local files at all, pass `--no-sync` (and optional `--cwd <REL>` or `--env KEY=VALUE`):

```bash
oxideswarm submit \
  --master <MASTER_IP>:8088 \
  --workspace oxideswarm-dev \
  --no-sync \
  --require-tool cargo \
  --wait \
  -- cargo test -p rusty_grid_core --lib -- --nocapture
```

### 4. Offload cargo test over MCP

When a coding agent is connected to `oxideswarm mcp` ([mcp-client-setup.md](mcp-client-setup.md)), it calls the `submit` tool (`crates/cli/src/mcp/submit.rs`) with `type: "command"`, `command: "cargo"`, `tools: ["cargo"]`, `workspace: { "name": "oxideswarm-dev", "sync_dir": "." }`, and `wait: true`. `scan_mcp_workspace_in_dir` (`crates/cli/src/mcp/submit.rs`) checks that `sync_dir` stays inside the MCP working directory without traversing symbolic links.

On the client machine (from the repository root). An MCP client keeps standard input open while a call runs; when standard input closes, `oxideswarm mcp` cancels the calls that are still running (their task ends with exit code `130`). To try the calls by hand, keep the pipe open with `sleep` and press Ctrl-C once the `id: 2` answer has arrived (a cold build can take several minutes):

```bash
{ printf '%s\n%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"offload","version":"1.0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"submit","arguments":{"type":"command","command":"cargo","args":["test","-p","rusty_grid_core","--lib"],"tools":["cargo"],"workspace":{"name":"oxideswarm-dev","sync_dir":"."},"wait":true}}}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"workspaces","arguments":{}}}'; sleep 900; } \
  | oxideswarm mcp --master <MASTER_IP>:8088
```

`wait_secs` is left out: with a workspace it defaults to the task timeout (`1800` s) plus 5 s, which covers a cold build. The JSON text inside `result.content[0].text` of response `id: 2` includes (output shortened):

```json
{
  "status": "completed",
  "task_id": "<TASK_ID>",
  "exit_code": 0,
  "duration_ms": <DURATION_MS>,
  "error": null,
  "stdout": "\nrunning <K> tests\n...",
  "stderr": "   Compiling ...\n    Finished `test` profile ...\n     Running unittests src/lib.rs ...\n",
  "truncated": true,
  "workspace": {
    "name": "oxideswarm-dev",
    "worker": "<WORKER_UUID>",
    "files": <N>,
    "uploaded_bytes": <BYTES>,
    "skipped": <SKIPPED>
  }
}
```

`uploaded_bytes` counts only the blobs that the master did not hold yet, so it is `0` when another workspace or an earlier `submit` already sent the same files. `skipped` counts any out-of-tree or chained symbolic links and special files left out of the scan. Output beyond the inline limit (`max_output_bytes`, default 16384) is cut in the middle and marked with `truncated`. On the warm second run with unchanged files, `"uploaded_bytes"` is `0` and neither `"stderr"` nor `"stdout"` contains `Compiling`. Response `id: 3` (`workspaces`) returns the master's affinity table as JSON, with `last_used_utc` in Unix seconds (`[{"name": "oxideswarm-dev", "worker": "<WORKER_UUID>", "last_used_utc": <UNIX_SECONDS>}]`). Because `oxideswarm mcp` executes pipelined tool calls concurrently, response `id: 3` may arrive before `id: 2`; match responses by their JSON-RPC `id`.

## Verify

Run the same workspace test a second time and inspect the workspace affinity map.

On the client machine:

```bash
oxideswarm submit \
  --master <MASTER_IP>:8088 \
  --workspace oxideswarm-dev \
  --require-tool cargo \
  --wait \
  -- cargo test -p rusty_grid_core --lib
oxideswarm workspaces --master <MASTER_IP>:8088
```

Expected output on the second (warm) run:

- Standard error reports zero uploaded bytes and Cargo skips `Compiling`:

```text
Workspace 'oxideswarm-dev': <N> files (<SIZE>); sent 0 of <M> blobs (0 B), <M> already on the master
Stderr:
    Finished `test` profile [unoptimized + debuginfo] target(s) in <S>s
     Running unittests src/lib.rs (target/debug/deps/rusty_grid_core-...)
```

- `oxideswarm workspaces` lists the worker affinity entry:

```text
Workspaces (1):
- oxideswarm-dev -> worker <WORKER_UUID> (last_used_utc: <TIMESTAMP>)
```

To measure cold sync versus warm no-change and one-file-touch runs automatically, run the grid benchmark harness (`benchmarks/grid/bench_grid.py`):

On the client machine:

```bash
python3 benchmarks/grid/bench_grid.py \
  --only c \
  --offload-master <MASTER_IP>:8088 \
  --offload-dir . \
  --offload-cargo-args "test -p rusty_grid_core --lib"
```

### Recorded two-machine run

Run on 2026-11-09 between 12:35 and 12:55 UTC, on one home LAN with a direct TCP link (`link:TCP/LAN`, no relay):

| Field | Value |
|---|---|
| Client and master | MacBook Air, Apple M5 (10 cores), 32 GiB, macOS (Darwin 27.2.0), AC power. Release build of `5c9e126`. The synced tree was the local commit `8743ed1` (`5c9e126` plus documentation edits), which the worker machine did not have |
| Worker (`--workspaces`, `--isolation off`) | Laptop with an Intel Core i7-1355U (10 cores, 12 threads), 16 GB, Windows 11 Home (build 26300). Release build of `5c9e126`, Rust 1.96.0 |
| Tree | 404 files, 10.1 MiB (405 blobs with the manifest); the two symbolic links were skipped with a warning |
| Command | `cargo test -p rusty_grid_core --lib`: 249 tests, all passed in every run |

| Run | Interface and workspace | Client wall clock | Worker time | Sent | `Compiling` lines |
|---|---|---|---|---|---|
| Cold | CLI, `oxideswarm-dev` | 210.7 s | 207 180 ms | 405 of 405 blobs (10.2 MiB) | 274, `rusty_grid_core` included (Cargo: `Finished` in 3m 17s) |
| Warm | CLI, `oxideswarm-dev` | 6.9 s | 6 499 ms | 0 of 405 blobs | none (Cargo: `Finished` in 0.78s) |
| Cold | MCP, `oxideswarm-mcp` | 207.4 s | `duration_ms` 207 123 | `uploaded_bytes: 0`: the master already held every blob from the CLI run | present (stderr truncated inline) |
| Warm | MCP, `oxideswarm-mcp` | 6.6 s | `duration_ms` 6 428 | `uploaded_bytes: 0` | none |

The `workspaces` tool and `oxideswarm workspaces` then listed both names on the Windows worker, for example `oxideswarm-dev -> worker 79e049ee-b7d4-480a-ab70-dd5745544be9 (last_used_utc: 1794227945)`. The second run of the same command took about 3 % of the first. Three more cold and warm pairs in fresh workspaces, with `--offline`, are the BENCH-1 (c) record in [benchmarks/grid/README.md](../../benchmarks/grid/README.md). On the same day, `oxideswarm join` on the Windows machine (under a temporary profile) saved the secret and the address and passed 8 of the doctor checks, with C5 skipped for lack of a GPU.

Later the same day the released `v0.1.0` archives repeated the CLI run on the same two machines, with the macOS archive as client and master and the Windows archive as worker. The run sent the 407 blobs to the new master in 30.0 s without recompiling, and then took 7.2 s warm, with 249 tests passed.

The run also found that a pipe which closes standard input cancels a running MCP call (task exit code `130`). Step 4 above keeps the pipe open for that reason.

### Recorded v0.4.10 LAN run (`2026-12-14`, macOS and Windows, `--isolation fs`)

Run on `2026-12-14` with official signed `v0.4.10` release binaries over a home LAN (`Link: TCP/LAN`, OXS-AUTH v3 `invite --code` / `join --code` with no shared `cluster.secret`):

| Field | Value |
|---|---|
| Release | `v0.4.10` (`rusty-grid 0.4.10`, Protocol `11`, Store Format `5`) |
| Client | macOS (`aarch64`, Apple M5, 10 cores, 32 GiB RAM), enrolled `client` member |
| Master | Windows 11 (`x86_64`, 20 threads, 48 GB RAM), `--master <MASTER_IP>:8088` |
| Worker (`--workspaces --isolation fs`) | macOS (`aarch64`, Apple M5, 10 cores, 32 GiB RAM), tags `os:macos`, `arch:aarch64`, `iso:fs`, `tool:cargo`, `feat:workspaces` |
| Crate | Minimal 2-file workspace (`Cargo.toml` + `src/lib.rs`, 3 unit tests, 708 B; 3 blobs with manifest) |

On the macOS client machine, inside the crate directory:

```bash
oxideswarm submit \
  --workspace adopt4-cargo-0410 \
  --require-tool cargo \
  --require-isolation fs \
  --wait \
  -- cargo test --offline
oxideswarm workspaces
```

Recorded results (cold upload + compile versus warm no-change re-run under macOS Seatbelt `--isolation fs`):

| Run | Client wait | Worker execution | Blobs sent | `Compiling` lines | Result |
|---|---|---|---|---|---|
| Cold | `1.054 s` | `931 ms` | `3 of 3 blobs (852 B), 0 already on the master` | `1` (`grid_demo v0.1.0`, `Finished` in `0.51 s`) | `Exit Code: 0` (`3 passed; 0 failed`) |
| Warm | `0.135 s` | `49 ms` | `0 of 3 blobs (0 B), 3 already on the master` | none (`Finished` in `0.00 s`) | `Exit Code: 0` (`3 passed; 0 failed`) |

Recorded warm output and workspace affinity entry:

```text
Workspace 'adopt4-cargo-0410': 2 files (708 B); sent 0 of 3 blobs (0 B), 3 already on the master
Task <TASK_UUID> completed successfully.
Worker: <WORKER_NAME> (<WORKER_UUID>)
Exit Code: 0
Execution Time: 49ms
Tasks: 1 finished, 0 failed, on 1 machines
Waited: 0.135 s    Sum of task times: 0.049 s
Stdout:
running 3 tests
test tests::clamps_slot_bounds ... ok
test tests::normalizes_windows_separators ... ok
test tests::reports_target_os ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

```text
Workspaces (1):
- adopt4-cargo-0410 -> worker <WORKER_UUID> (last_used_utc: 1797261317)
```

## Container builds

Under `--isolation fs` or `fs+net` a task cannot reach Docker (the Unix socket or the Windows pipe is refused). If the work builds containers, run it on a separate worker started with `--isolation off --tag test-runner` and submit with `--require-tag test-runner`. That worker is unconfined: read the risk in [Is it safe?](is-it-safe.md#what-a-confined-task-cannot-do-in-plain-words) before you do this.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `Warning: no connected worker supports workspaces yet; the task will wait` | No connected worker was started with `--workspaces`, or the worker is running an older binary | Restart the worker with `--workspaces` (`RUSTY_GRID_WORKSPACES=1`) and check `oxideswarm workers --json` for `feat:workspaces`. |
| `Warning: no connected worker matches the placement constraints (require:tool=cargo)` | No connected worker found `cargo` in `PATH` during its start-up probe (or `HOME`/`USERPROFILE` was overridden without `CARGO_HOME`/`RUSTUP_HOME`) | Install Rust on the worker host, ensure `~/.cargo/bin` (`%USERPROFILE%\.cargo\bin` on Windows) is in `PATH` (and export `CARGO_HOME` and `RUSTUP_HOME` if running under a temporary `HOME`/`USERPROFILE`), then restart the worker. |
| `workspace source ... has more than 100000 files` or `more than 2147483648 bytes` | A large build or data directory is not listed in `.gitignore` or `.ignore` | Add generated directories to `.gitignore` or `.ignore`, or raise `--workspace-max-files <N>` and `--workspace-max-mb <MB>` on `submit` or `oxideswarm mcp`. |
| `invalid workspace name '...'` | The workspace name uses uppercase letters, path separators, leading punctuation, or a reserved Windows device name (`con`, `nul`, `com1`, ...) | Use 1 to 64 lowercase ASCII characters from `[a-z0-9][a-z0-9._-]{0,63}` without a trailing `.` or space (`validate_workspace_name` in `crates/core/src/task.rs`). |
| A second `submit --workspace <NAME>` waits in `Queued` while the first is still running | The scheduler allows at most one active (`Scheduled` or `Running`) task per workspace name at a time so two Cargo processes do not contend on `target/` | Wait for the running task in `<NAME>` to finish, or use a second workspace name (`<NAME>-2`) if you want an independent build tree. |
| Cargo fails with `attempt to download ...` when `--offline` or `--isolation fs+net` is used | Crate dependencies are not cached in the worker's `$CARGO_HOME` or vendored in the workspace tree | Run once without `--offline` (under `--isolation fs` or `off`) so Cargo populates `$CARGO_HOME/registry`, or vendor dependencies in the repository before running under `--isolation fs+net`. |
