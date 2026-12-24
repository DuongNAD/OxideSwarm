# Offload cargo test to another machine

## Goal

Sync a local Rust repository from your development machine into a persistent workspace on a second machine (`--workspaces`), run `cargo test` remotely, and reuse its remote `target/` directory on subsequent runs with only changed files uploaded.

## Prerequisites

- Two machines (any mix of macOS, Windows, and Linux) on a LAN or connected via `--p2p`.
- Rust (`cargo` and `rustc` in `PATH`) installed on the worker machine.
- A local Rust repository checkout on the client machine (this guide uses OxideSwarm and `ripgrep 16.0.0`).

## Happy path (8 steps)

### 1. Install OxideSwarm on both machines (`v0.5.1`)

On macOS or Linux:

```bash
curl -fsSLO https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.sh
bash install.sh
export PATH="$HOME/.local/bin:$PATH"
```

On Windows (PowerShell):

```powershell
Invoke-WebRequest -UseBasicParsing -Uri https://raw.githubusercontent.com/DuongNAD/OxideSwarm/master/scripts/install.ps1 -OutFile install.ps1
powershell -ExecutionPolicy Bypass -File .\install.ps1
$env:PATH = "$env:LOCALAPPDATA\OxideSwarm\bin;$env:PATH"
```

*(Add that directory to your shell profile or Windows User `PATH` if you open new terminals.)*

### 2. Start the master on your primary machine

```bash
oxideswarm master --listen 0.0.0.0:8088
```

*(On Windows, allow the Windows Defender Firewall inbound prompt for your private network if it appears. For machines on different networks, add `--p2p`.)*

### 3. Pair the second machine (same LAN)

On the master machine, create a one-time pairing code:

```bash
oxideswarm invite --code
```

On the second machine, join with that code and confirm the matching 6-digit check on both machines (for another network over `--p2p`, see [add-a-machine.md](add-a-machine.md)):

```bash
oxideswarm join --code <N>-<word>-<word>
```

### 4. Start the worker with persistent workspaces enabled

On the worker machine (macOS / Linux):

```bash
oxideswarm worker --master <MASTER_IP>:8088 --workspaces --isolation fs
```

On a Windows worker machine (PowerShell, non-elevated):

```powershell
oxideswarm worker --master <MASTER_IP>:8088 --workspaces --isolation fs
```

*(On Windows, the first `--isolation fs` start prepares AppContainer read ACLs on your Rust/MSVC toolchains; wait 30–60 s until the worker logs that it is connected. For trusted personal machines where you want crates.io downloads into the worker's shared host cache, use `--isolation off`. Before the first run, read [Dependencies under `--isolation fs`](#dependencies-under---isolation-fs).)*

### 5. Verify the cluster and worker capabilities

On the client machine:

```bash
oxideswarm doctor --master <MASTER_IP>:8088
oxideswarm workers --master <MASTER_IP>:8088 --json
```

Confirm `doctor` reports `0 failed` and the remote worker's `tags` include `state:connected`, `feat:workspaces`, and `tool:cargo` (plain `oxideswarm workers` hides capability tags).

### 6. Run `cargo test` on the remote worker (first / cold run)

From the root of your Rust repository on the client machine (workspace names must be lowercase `[a-z0-9._-]`). This is the command for a **macOS or Linux worker** with `--isolation fs`:

```bash
oxideswarm submit \
  --master <MASTER_IP>:8088 \
  --workspace oxideswarm-dev \
  --require-tool cargo \
  --env CARGO_HOME=.cargo-home \
  --wait \
  -- cargo test -p rusty_grid_core --lib
```

For a **Windows worker**, leave out the `--env` line (the worker refuses it) and prepare the dependencies first: see [Dependencies under `--isolation fs`](#dependencies-under---isolation-fs).

### 7. Re-run after an edit (second / warm run)

Run the exact same command again. Only changed files upload (`sent 0 of <M> blobs (0 B)` when unchanged), and Cargo reuses the workspace's own `target/` directory on the worker. A `CARGO_TARGET_DIR` that the worker was started with does not reach workspace tasks (releases after `0.5.1`; up to `0.5.1` it did when the worker ran without `--isolation`, and the build output landed there). To choose another folder, pass `--env CARGO_TARGET_DIR=<DIR>` with the task.

### 8. Or run the cold + warm demo script with a local comparison

The demo scripts wrap steps 5-7 and print a 5-line timing and sync summary ([README](../../examples/demo-cargo-test/README.md)). They are in the repository, not in the release archives or installers, so clone it once on the client machine. Then run the script from the root of your own Rust project.

macOS, Linux, or Git Bash (the `--env` pair is for a macOS or Linux worker; leave it out for a Windows worker):

```bash
git clone --depth 1 https://github.com/DuongNAD/OxideSwarm.git "$HOME/OxideSwarm"
cd /path/to/your-rust-project
bash "$HOME/OxideSwarm/examples/demo-cargo-test/run.sh" --master <MASTER_IP>:8088 \
  --env CARGO_HOME=.cargo-home --compare
```

Windows PowerShell (add `--env CARGO_HOME=.cargo-home` only for a macOS or Linux worker):

```powershell
git clone --depth 1 https://github.com/DuongNAD/OxideSwarm.git "$HOME\OxideSwarm"
cd C:\path\to\your-rust-project
powershell -ExecutionPolicy Bypass -File "$HOME\OxideSwarm\examples\demo-cargo-test\run.ps1" --master <MASTER_IP>:8088 --compare
```

## Verify

On a successful cold + warm cycle you see:

- **Cold run (`stderr`):** `Workspace '<NAME>': <N> files (<SIZE>); sent <M> of <M> blobs (<SIZE>), 0 already on the master` followed by Cargo compilation lines.
- **Warm run (`stderr`):** `Workspace '<NAME>': <N> files (<SIZE>); sent 0 of <M> blobs (0 B), <M> already on the master` with no recompilation.
- **Both runs (`stdout`):** `Exit Code: 0`, `Worker: <WORKER_NAME> (<WORKER_UUID>)`, `Execution Time: <MS>ms`, and `test result: ok. <K> passed; 0 failed`.
- `oxideswarm workspaces --master <MASTER_IP>:8088` lists `<NAME>` pinned to that worker.

## Recorded two-machine run

### Recorded `v0.4.10` rehearsal (`2026-12-15`, macOS Apple M5, `--isolation fs`)

| Project (pinned commit) | Release | Cold remote (`Waited` / `Exec`) | Warm remote (`Waited` / `Exec`) | Local Mac M5 (cold / warm) | Blobs synced (cold -> warm) | Result |
|---|---|---:|---:|---:|---|---|
| OxideSwarm `d6f3db83` (`cargo test --locked --offline -p rusty_grid_core --lib`) | `v0.4.10` | `40.46 s` / `32.91 s` | `7.90 s` / `7.86 s` | `31.70 s` / `7.89 s` | `1,186` (`35.2 MiB`) -> `0` (`0 B`) | `365 passed; 0 failed; 1 ignored` |
| `BurntSushi/ripgrep` `16.0.0` (`669cb4c7`, `cargo test --locked --bin rg`) | `v0.4.10` | `5.47 s` / `4.69 s` | `0.08 s` / `0.06 s` | `8.12 s` / `1.25 s` *(full suite)* | `210` (`3.2 MiB`) -> `0` (`0 B`) | `118 passed; 0 failed` |

### Recorded `v0.4.10` LAN run (`2026-12-14`, macOS and Windows, `--isolation fs`)

| Field | Value |
|---|---|
| Release | `v0.4.10` (`rusty-grid 0.4.10`, Protocol `11`, Store Format `5`), OXS-AUTH v3 LAN (`invite --code` / `join --code`) |
| Client / Master / Worker | macOS M5 client -> Windows 11 master -> macOS M5 worker (`--workspaces --isolation fs`) |
| Crate | Minimal 2-file workspace (`708 B`, 3 unit tests, 3 blobs) |
| Cold / Warm | Cold `1.054 s` (`931 ms` exec, `3/3` blobs `852 B`) -> Warm `0.135 s` (`49 ms` exec, `0/3` blobs `0 B`), `3 passed; 0 failed` |

## Container builds

Under `--isolation fs` or `fs+net` a task cannot reach Docker (the Unix socket or the Windows pipe is refused). If the work builds containers, run it on a separate worker started with `--isolation off --tag test-runner` and submit with `--require-tag test-runner`. That worker is unconfined: read the risk in [Is it safe?](is-it-safe.md#what-a-confined-task-cannot-do-in-plain-words) before you do this.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `oxideswarm: command not found` right after install | `install.sh` / `install.ps1` writes to `~/.local/bin` or `%LOCALAPPDATA%\OxideSwarm\bin` without editing your shell profile | Run `export PATH="$HOME/.local/bin:$PATH"` (macOS/Linux) or `$env:PATH = "$env:LOCALAPPDATA\OxideSwarm\bin;$env:PATH"` (PowerShell). |
| `Warning: no connected worker supports workspaces yet; the task will wait` | Worker started without `--workspaces`, or is still running first-start Windows `--isolation fs` ACL prep (`30–60 s`) | Wait for the worker to log connected, or restart it with `--workspaces` (`RUSTY_GRID_WORKSPACES=1`). |
| `Warning: no connected worker matches the placement constraints (require:tool=cargo)` | Worker did not find `cargo` on `PATH` at startup | Ensure `~/.cargo/bin` (`%USERPROFILE%\.cargo\bin`) is on `PATH` before starting the worker, then restart it. |
| `Access is denied` / `Operation not permitted` under `$CARGO_HOME/registry` with `--isolation fs` | A confined task can read the worker's `CARGO_HOME` but not write it, so Cargo cannot store newly downloaded crates there | See [Dependencies under `--isolation fs`](#dependencies-under---isolation-fs). |
| `task CARGO_HOME '.cargo-home' must point inside the task sandbox` (Windows worker) | A Windows worker refuses a relative `CARGO_HOME` under `--isolation fs` | Remove `--env CARGO_HOME=.cargo-home` and use one of the Windows choices in [Dependencies under `--isolation fs`](#dependencies-under---isolation-fs). |
| `sandbox-exec: execvp() of '.../.cargo/bin/cargo' failed: Operation not permitted` (macOS) | Worker started with a custom `CARGO_HOME` that does not contain the `cargo` binary | Keep `CARGO_HOME` pointing at the directory holding `cargo` on the worker, and use `--env CARGO_HOME=.cargo-home` on `submit` if you need a writable cache (macOS and Linux workers). |
| `invalid workspace name '...'` | Name uses uppercase letters, path separators, leading punctuation, trailing `.`, or a reserved Windows device name (`con`, `nul`, `com1`) | Use 1–64 lowercase ASCII characters from `[a-z0-9][a-z0-9._-]{0,63}` without a trailing `.`. |
| `workspace source ... has more than 100000 files` or `more than 2147483648 bytes` | Large untracked directory is not ignored | Add generated folders to `.gitignore` / `.ignore`, or raise `--workspace-max-files` and `--workspace-max-mb`. |
| A test fails with `PermissionDenied` on symlinks outside the tree under `--isolation fs` | OS isolation confines filesystem access to the workspace tree and temp directory | Re-run a unit-test subset (`--bin <NAME>` / `--lib`) or use `--isolation off` on trusted machines you own. |

## More

### Dependencies under `--isolation fs`

A confined task can read the worker's `CARGO_HOME` but cannot write it. On a worker that has not downloaded your project's crates yet, plain `cargo test` therefore fails for a project with dependencies. Choose one:

| Choice | macOS / Linux worker | Windows worker |
|---|---|---|
| `--env CARGO_HOME=.cargo-home` on `submit`: Cargo downloads into the workspace, and later runs reuse it (it counts toward the workspace quota) | Works | Refused: the path is relative |
| Vendor on the client (below): the crates sync with your files, so the worker downloads nothing | Works | Expected to work; not tested |
| Run `cargo fetch --locked` on the worker machine, in a copy of the project with the same `Cargo.lock`, as the user that runs the worker, then restart the worker | Works | Expected to work; not tested |
| Start the worker with `--isolation off` (only for your own machines and code you trust: tasks are not confined) | Works | Works |

To vendor, run `cargo vendor` in the project root and add the `[source.*]` lines it prints to `.cargo/config.toml` (create the file if it does not exist). Do not add `vendor/` to `.gitignore`, or it is not synced.

On macOS the first three choices were run with the `0.5.0` binary and a crate with one dependency. The Linux and Windows entries follow from the worker's code (`crates/worker/src/isolation/`) and were not run.

### How workspace sync works under the hood

1. `scan_workspace_source` (`crates/cli/src/blobs.rs`) walks `.` (or `--sync <DIR>`), honors `.gitignore`, `.ignore`, and `.git/info/exclude`, skips `.git/` and ignored directories such as `target/`, and hashes regular files with BLAKE3.
2. `upload_inputs` asks the master which blobs are missing and uploads only new blobs (up to 8 blobs and 16 requests in flight).
3. `Engine::place` (`crates/master/src/scheduler.rs`) schedules onto a worker with `WORKSPACES` and `tool:cargo`, preferring the worker with affinity for `<NAME>`, and serializes concurrent tasks targeting the same workspace name.
4. `WorkspaceGuard::sync` (`crates/worker/src/workspace.rs`) updates changed files and removes deleted tracked files inside `<workspace_root>/<NAME>/tree` while preserving untracked build artifacts like `target/` (default quota `20480` MiB per workspace; roots: `~/Library/Caches/oxideswarm/workspaces` on macOS, `~/.cache/oxideswarm/workspaces` on Linux, `%LOCALAPPDATA%\oxideswarm\workspaces` on Windows).
5. To run a second command in the same remote workspace without re-scanning local files, pass `--no-sync` (plus optional `--cwd <REL>` or `--env KEY=VALUE`).

### Offload `cargo test` over MCP (coding agents)

When a coding agent connects to `oxideswarm mcp` ([mcp-client-setup.md](mcp-client-setup.md)), it calls `submit` with `type: "command"`, `command: "cargo"`, `args: ["test", "-p", "rusty_grid_core", "--lib"]`, `tools: ["cargo"]`, `workspace: { "name": "oxideswarm-dev", "sync_dir": "." }`, and `wait: true` (or `wait_ms` up to `120000`; note that single-task `submit` with `wait: true` uses a `30 s` `Q55` poll slice by default and returns `status: "running"` so the agent can continue polling with `task_result`, or pass `wait_secs` for a longer synchronous wait). For a macOS or Linux worker with `--isolation fs`, add `"env": { "CARGO_HOME": ".cargo-home" }` to the call.

```bash
{ printf '%s\n%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"offload","version":"1.0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"submit","arguments":{"type":"command","command":"cargo","args":["test","-p","rusty_grid_core","--lib"],"tools":["cargo"],"env":{"CARGO_HOME":".cargo-home"},"workspace":{"name":"oxideswarm-dev","sync_dir":"."},"wait":true,"wait_secs":600}}}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"workspaces","arguments":{}}}'; sleep 600; } \
  | oxideswarm mcp --master <MASTER_IP>:8088
```

*(This checks the call by hand; a coding agent makes it through its MCP client. Closing standard input cancels running MCP calls with exit code `130`, so `sleep 600` keeps the pipe open for ten minutes. Press Ctrl+C once response `id: 2` has arrived.)*
