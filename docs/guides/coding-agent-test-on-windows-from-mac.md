# Let a coding agent test on Windows from a Mac

## Goal

Connect a coding agent on macOS to `oxideswarm mcp` so it can compile and run Windows-specific tests on a remote Windows worker under `--isolation fs`, without SSH or manual file copies.

## Prerequisites

- **Master machine** running signed `v0.4.10` `oxideswarm master` with OXS-AUTH v3 enrollment enabled (see [two-machine-cluster.md](two-machine-cluster.md) and [add-a-machine.md](add-a-machine.md)).
- **Windows worker machine** enrolled in the cluster with Rust (`rustc` / `cargo`) installed and running `oxideswarm.exe worker --isolation fs`.
- **macOS client machine** (Apple Silicon or Intel) with signed `v0.4.10` `oxideswarm` installed (see [README.md](../../README.md)) and enrolled as a `client` member via `oxideswarm join --code` or a USB setup kit.
- A coding agent that speaks the Model Context Protocol over stdio (Claude Code, Codex, or Cursor; see [mcp-client-setup.md](mcp-client-setup.md)).

## Steps

### 1. Start the Windows worker with filesystem isolation

On the Windows worker machine, start the worker with `--isolation fs` so every task runs inside an AppContainer sandbox and advertises `os:windows`, `iso:fs`, and `tool:rustc`:

```powershell
oxideswarm.exe worker `
  --master <MASTER_IP>:8088 `
  --name win-worker `
  --isolation fs
```

### 2. Confirm the Windows worker from your Mac

On the macOS client machine, check that the Windows worker is connected with `os:windows`, `iso:fs`, and `tool:rustc` (or `tool:cargo`) and that cluster health passes:

```bash
oxideswarm doctor --expect-workers 2
```

### 3. Register `oxideswarm mcp` in your coding agent on macOS

On the macOS client machine, point your MCP client at the `oxideswarm` binary with `mcp` as its argument (no `--insecure` flag is needed once `oxideswarm join` has written `rusty-grid.toml` and `node.key` in `~/.oxideswarm`; see [mcp-client-setup.md](mcp-client-setup.md) for client-specific config paths):

```json
{
  "mcpServers": {
    "oxideswarm": {
      "command": "/Users/<USER>/.local/bin/oxideswarm",
      "args": ["mcp"]
    }
  }
}
```

Launch your coding agent from the project root directory. `oxideswarm mcp` refuses to stage files outside its current working directory (`crates/cli/src/mcp/handlers.rs`).

### 4. Ask the coding agent to run a Windows test over MCP

Create a small test file inside your working directory that exercises Windows-only path semantics (`win_path_test.rs`). On the macOS client machine:

```bash
cat > win_path_test.rs <<'RS'
use std::path::Path;

fn is_windows_drive_path(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

#[test]
fn runs_on_real_windows_worker() {
    assert_eq!(std::env::consts::OS, "windows");
    assert_eq!(std::path::MAIN_SEPARATOR, '\\');
}

#[test]
fn recognizes_drive_qualified_paths() {
    assert!(is_windows_drive_path(r"C:\Users\dev\project"));
    assert!(!is_windows_drive_path("/Users/dev/project"));
    assert!(Path::new(r"C:\Windows\System32").is_absolute());
}

#[test]
fn rejects_parent_traversal() {
    let p = Path::new(r"src\..\secret.txt");
    assert!(p.components().any(|c| matches!(c, std::path::Component::ParentDir)));
}
RS
```

Your coding agent calls the `workers` tool to confirm an `os:windows` worker is connected, then calls `submit` with `"os": "windows"`, `"isolation": "fs"`, `"tools": ["rustc"]`, and `"files": ["win_path_test.rs:win_path_test.rs"]`. For a full Cargo repository on a Windows worker started with `--workspaces`, pass `"workspace": "<name>"` instead of `"files"` (see [offload-cargo-test.md](offload-cargo-test.md)).

## Verify

Send `initialize`, `workers`, and `submit` JSON-RPC frames over stdio from the macOS client machine in the directory containing `win_path_test.rs`:

```bash
python3 - <<'PY'
import json, subprocess

proc = subprocess.Popen(
    ["oxideswarm", "mcp"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    text=True,
)

def rpc(msg):
    proc.stdin.write(json.dumps(msg) + "\n")
    proc.stdin.flush()
    return json.loads(proc.stdout.readline())

print(json.dumps(rpc({
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
        "protocolVersion": "2024-11-05",
        "capabilities": {},
        "clientInfo": {"name": "macos-coding-agent", "version": "1.0"}
    }
})))
proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
proc.stdin.flush()

print(json.dumps(rpc({
    "jsonrpc": "2.0",
    "id": 3,
    "method": "tools/call",
    "params": {
        "name": "submit",
        "arguments": {
            "command": "cmd.exe",
            "args": ["/d", "/c", "rustc --test win_path_test.rs -o win_path_test.exe && .\\win_path_test.exe"],
            "os": "windows",
            "isolation": "fs",
            "tools": ["rustc"],
            "files": ["win_path_test.rs:win_path_test.rs"],
            "wait": True,
            "timeout_secs": 60
        }
    }
}), indent=2))
proc.stdin.close()
proc.wait(timeout=15)
PY
```

Expected: `initialize` returns `"serverInfo": {"name": "oxideswarm", "version": "0.4.10"}`, and response `id: 3` returns `"isError": false` with `"exit_code": 0` and `"3 passed; 0 failed"` in `stdout`.

### Recorded v0.4.10 LAN run (`2026-12-14`, macOS client to Windows 11 worker, `--isolation fs`)

Run on `2026-12-14` with official signed `v0.4.10` release binaries over a home LAN (`Link: TCP/LAN`, OXS-AUTH v3 `invite --code` / `join --code` with no shared `cluster.secret`):

| Field | Value |
|---|---|
| Release | `v0.4.10` (`rusty-grid 0.4.10`, Protocol `11`, Store Format `5`) |
| Client machine (MCP host) | macOS (`aarch64`, Apple M5, 10 cores, 32 GiB RAM), enrolled `client` member |
| Master machine | Windows 11 (`x86_64`, 20 threads, 48 GB RAM), `--master <MASTER_IP>:8088` |
| Windows worker | Windows 11 (`x86_64`, 12 cores, 16 GB RAM), `--isolation fs --max-concurrency 2`, tags `os:windows`, `arch:x86_64`, `iso:fs`, `tool:rustc`, `tool:cargo` |
| Pre-check (`oxideswarm doctor --expect-workers 2` from macOS) | `12 passed, 0 warnings, 0 failed, 0 skipped` (`C1` `15 ms` without cluster secret; `C4` Windows worker `60 ms [iso:fs]`, macOS worker `11 ms [iso:fs]`; `C7` `0` relayed; `C8` upload `52.8 MB/s`, Windows fetch `19.4 MB/s`) |

Recorded MCP `initialize` response (from macOS `oxideswarm mcp`):

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "capabilities": {
      "tools": {}
    },
    "protocolVersion": "2024-11-05",
    "serverInfo": {
      "name": "oxideswarm",
      "version": "0.4.10"
    }
  }
}
```

Recorded MCP `submit` response (`id: 3`, compiled and executed inside Windows 11 AppContainer `--isolation fs`):

```json
{
  "artifacts": [],
  "captured_bytes": 235,
  "duration_ms": 1595,
  "error": null,
  "exit_code": 0,
  "machines": 1,
  "status": "completed",
  "stderr": "",
  "stdout": "\nrunning 3 tests\ntest recognizes_drive_qualified_paths ... ok\ntest rejects_parent_traversal ... ok\ntest runs_on_real_windows_worker ... ok\n\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n",
  "task_id": "<TASK_UUID>",
  "task_time_sum_ms": 1595,
  "truncated": false,
  "waited_ms": 1676,
  "worker_truncated": false
}
```

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `Staged files error: path '...' is outside the working directory '...'` | `oxideswarm mcp` confines `files` staging to its current working directory so a prompt cannot exfiltrate unrelated host files | Start `oxideswarm mcp` with the repository root as its working directory and pass relative `<local>:<remote>` entries in `files`. |
| `Property 'files' must be an array of strings` | Passed a JSON object map instead of `"local:remote"` strings | Pass `"files": ["win_path_test.rs:win_path_test.rs"]` (an array of strings matching `crates/cli/src/mcp/schema.rs`). |
| Task waits in `Queued` or fails as unfulfillable for `os:windows` + `iso:fs` | No connected Windows worker is running with `--isolation fs` and `rustc` in `PATH` | Run `oxideswarm workers` from macOS and confirm a connected worker advertises `os:windows`, `iso:fs`, and `tool:rustc`. |
| Windows task fails to spawn a tool installed outside `System32` / Rust toolchain | Windows AppContainer (`--isolation fs`) only grants read/execute access to system directories, the sandbox, and explicitly allowlisted toolchains | Restart the Windows worker with `--isolation-read-dir "<PATH>"` pointing to the specific toolchain directory (see [gpu-workloads.md](gpu-workloads.md)). |
| Task cancels with exit code `130` before results return | The MCP client closed stdin immediately after sending `submit` | Keep the stdio pipe open until the JSON-RPC response arrives (design 0030). |
