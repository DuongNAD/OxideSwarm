# 0115: Python client SDK over the `oxideswarm mcp` stdio server (ECO-6)

Status: Draft (design only; builds nothing)
Created: 2026-12-01    Updated: 2026-12-02

## Summary

This design specifies the first deliverable of `ECO-6` ([BACKLOG.md](../BACKLOG.md), `Q10` in
[ROADMAP.md](../ROADMAP.md)): a zero-dependency Python client SDK (`sdk/python/`) that wraps the
`oxideswarm mcp` stdio JSON-RPC 2.0 server with typed calls for `status`, `workers`, `submit`,
`task_result`, and `cancel`. Wrapping the local `oxideswarm` subprocess isolates Python callers
from internal bincode/QUIC `ClientMessage` and `ClientResponse` protocol changes while keeping auth
and sandbox boundaries inside the Rust CLI binary.

## Context

- `crates/cli/src/mcp.rs` exposes a line-delimited JSON-RPC 2.0 stdio server (`MCP_PROTOCOL_VERSION`
  `"2024-11-05"`, server name `"oxideswarm"`), reserving `stdout` for `\n`-terminated JSON-RPC
  responses and notifications while routing diagnostics to `stderr`.
- `available_tools()` in `crates/cli/src/mcp.rs` registers eight tools; this design scopes the
  initial typed Python SDK surface to the five core task lifecycle tools:
  - `status` (`crates/cli/src/mcp/status.rs`): cluster summary (`total_tasks`, `pending_tasks`,
    `running_tasks`, `completed_tasks`, `failed_tasks`, `connected_workers`, `total_workers`,
    `active_bytes`, `max_active_bytes`, optional `store_error`, optional `workers`) or single-task
    state when `task_id` is passed.
  - `workers` (`crates/cli/src/mcp/workers.rs`): filtered connected/known worker summaries.
  - `submit` (`crates/cli/src/mcp/submit.rs`): submits `command`, `shell`, `gpu`, or `compile`
    tasks (optionally waiting with `wait=True`, `outputs`, `output_dir`, `workspace`, `verify`, or
    `matrix`), returning either an immediate submission ack, a completed result, or a timeout report.
  - `task_result` (`crates/cli/src/mcp/task_result.rs`): queries or waits (`wait=True`,
    `timeout_secs` / `wait_secs`) for task outcomes and downloads outputs into `output_dir`.
  - `cancel` (`crates/cli/src/mcp/cancel.rs`): cancels a queued or running task by UUID.
- Concurrency, progress, and shutdown semantics already exist in the Rust server: concurrent
  `tools/call` dispatch (`run_stdio_server`), client cancellation via `notifications/cancelled` and
  `notifications/progress` updates ([design 0012](0012-mcp-concurrent-deadlines-and-cancel.md)),
  and a `4 s` stdin EOF grace window ([design 0030](0030-mcp-post-reply-cancel-and-p2p-endpoint-lifecycle.md)).
- `run_mcp` refuses a remote or `auto`-discovered master without a cluster credential and exits
  with code `6` before reading `stdin` ([mcp-client-setup.md](../guides/mcp-client-setup.md)).
- Today, Python scripts invoke the CLI one command at a time (`docs/guides/python-script-on-a-chosen-machine.md`
  is in draft PR #493), paying process startup cost on every poll and parsing CLI text or
  ad-hoc `--json` schemas.

## Goals

- **G1.** Provide a typed, idiomatic Python 3.10+ SDK (`oxideswarm-sdk`) over `oxideswarm mcp` with
  zero third-party runtime dependencies (`stdlib` only).
- **G2.** Expose typed methods and result dataclasses for `status`, `workers`, `submit`,
  `task_result`, and `cancel`, preserving the underlying security guarantees of `oxideswarm mcp`.
- **G3.** Decouple the public Python API version (`ECO-6`) from internal Rust wire versions
  (`PROTOCOL_VERSION_CURRENT`, [design 0040](0040-protocol-versioning.md)) so internal protocol
  bumps do not break existing Python callers.
- **G4.** Surface clear, typed Python exceptions for startup auth failure (exit code `6`), premature
  process exit, malformed JSON-RPC frames, client timeouts, and MCP tool errors (`isError: true`).

## Non-goals

- Re-implementing bincode serialization, cluster HMAC/OXS-AUTH v3 handshakes, or iroh P2P QUIC
  tunnels directly in Python.
- Adding a new HTTP/REST daemon API on the master (`ClientMessage` over `oxideswarm mcp` already
  handles master authentication, discovery, and blob staging).
- Writing SDK code or tests in this PR (`ECO-6` step 1 is design only; implementation lands in a
  follow-up PR once open decisions D6 are settled).
- Covering `shard`, `doctor`, and `workspaces` in step 1 (planned for a follow-up minor release;
  an untyped `call_tool(name, arguments)` escape hatch covers them in the meantime).

## Design

### D1: Transport and process lifecycle

`OxideSwarmClient` (sync context manager) owns one child `oxideswarm mcp` subprocess (`subprocess.Popen`
with `stdin=PIPE`, `stdout=PIPE`, `stderr=PIPE`, text UTF-8 line buffering on POSIX and Windows):

1. **Binary and flags:** Resolves the executable from an explicit `binary` argument, `OXIDESWARM_BIN`,
   or `shutil.which("oxideswarm")`. Spawns `[binary, "mcp", ...]` with optional `--master`,
   `--workspace-max-files`, `--workspace-max-mb`, `--insecure`, and working directory `cwd`.
2. **Handshake:** Sends `initialize` (`protocolVersion: "2024-11-05"`, `clientInfo: {"name": "oxideswarm-python-sdk", "version": ...}`)
   and waits for the matching response, then sends `notifications/initialized`. Optionally calls
   `tools/list` on demand or during startup validation to verify required tools exist.
3. **Reader and stderr threads:** A background `stdout` reader thread demultiplexes JSON-RPC
   responses by integer `id` onto per-call queues (`concurrent` calls supported safely under a
   lock, matching `run_stdio_server` concurrency) and dispatches `notifications/progress` frames
   to any registered per-call callback. A bounded daemon `stderr` reader thread drains lines into a
   ring buffer (e.g., last 64 KiB) so `oxideswarm mcp` logs never fill the OS pipe buffer.
4. **Shutdown (`close()` / `__exit__`):** Closes `stdin` to signal EOF (allowing the server's `4 s`
   EOF grace window of design 0030 for in-flight post-reply cancels to finish), waits up to a
   bounded timeout (`5 s` default), and falls back to `terminate()` then `kill()` if stuck.

### D2: Typed Python API surface, error mapping, and timeouts

#### D2.1: Client entrypoint and method sketch

All methods run synchronously on `OxideSwarmClient` using Python 3.10+ `@dataclass(frozen=True)`
types (no runtime dependencies outside the standard library):

```python
from oxideswarm import ClientTimeoutError, OxideSwarmClient, ProtocolError, ToolError

with OxideSwarmClient.connect(
    binary="oxideswarm",
    master="127.0.0.1:4510",
    default_rpc_timeout=30.0,
    shutdown_timeout=5.0,
) as client:
    info = client.status(workers=True)
    gpu_workers = client.workers(gpu_only=True)
    res = client.submit(
        command="python",
        args=["train.py"],
        wait=True,
        timeout_secs=120,
        wait_secs=125,
    )
    print(res.exit_code, res.stdout)
```

Core typed methods (plus `call_tool` for newer tools):

- **`OxideSwarmClient.connect(*, binary: str | Path = "oxideswarm", master: str | None = None, config_path: str | Path | None = None, default_rpc_timeout: float = 30.0, shutdown_timeout: float = 5.0) -> OxideSwarmClient`**
  Spawns `oxideswarm mcp`, runs `initialize` + `notifications/initialized` + `tools/list`, and
  supports `with OxideSwarmClient.connect(...) as client:` context management.
- **`client.status(task_id: str | None = None, *, workers: bool = False, rpc_timeout: float | None = None) -> ClusterStatus | TaskStatusInfo`**
  Calls MCP tool `status`. `ClusterStatus` exposes `cluster_status`, `master`, `total_workers`,
  `connected_workers`, `total_tasks`, `pending_tasks`, `running_tasks`, `completed_tasks`,
  `failed_tasks`, `active_bytes`, `max_active_bytes`, `store_error`, and optional
  `workers: list[WorkerSummary]`. When `task_id` is given, returns `TaskStatusInfo` (`task_id`,
  `status`, `state`, `assigned_worker`, `error`).
- **`client.workers(*, connected_only: bool = True, os: str | None = None, arch: str | None = None, gpu_only: bool = False, rpc_timeout: float | None = None) -> list[WorkerSummary]`**
  Calls MCP tool `workers` and returns `WorkerSummary` items (`name`, `id`, `cpu_cores`, `ram_mb`,
  `vram_mb`, `has_gpu`, `is_simulated_gpu`, `gpu_device_name`, `tags`, `connected`).
- **`client.submit(...) -> SubmittedTask | CompletedTaskResult | TimedOutSubmit | MatrixSubmitResult`**
  Calls MCP tool `submit`. Parameters mirror `available_tools()["submit"]`:
  - Execution: `command`, `task_type` (`"command" | "shell" | "gpu" | "compile"`), `args`,
    `script`, `interpreter`, `stdin`, `source_files`, `env`, `matrix_dim`, `work_group_size`.
  - Placement: `cores`, `ram_mb`, `vram_mb`, `gpu`, `os`, `arch`, `worker`, `isolation`,
    `require_tags`, `tools`, `repeatable`.
  - Files and outputs: `files`, `workspace` (`WorkspaceSpec(name, sync_dir, cwd)`), `outputs`,
    `output_dir`.
  - Timing and verification: `wait`, `timeout_secs`, `wait_secs`, `max_retries`,
    `max_output_bytes`, `verify`, `verify_file`, `verify_any_system`, `matrix`,
    `max_matrix_cells`, `on_progress`, `rpc_timeout`.
  - Note: when `matrix` is passed, `submit` returns a typed `MatrixSubmitResult` (per-cell records)
    rather than a single `CompletedTaskResult`.
- **`client.task_result(task_id: str, *, wait: bool = False, timeout_secs: int | None = None, wait_secs: int | None = None, output_dir: str | Path | None = None, max_output_bytes: int | None = None, on_progress: Callable[[ProgressEvent], None] | None = None, rpc_timeout: float | None = None) -> TaskResultOutcome`**
  Calls MCP tool `task_result`. Returns `CompletedTaskResult` (`task_id`, `status`, `exit_code`,
  `stdout`, `stderr`, `truncated`, `worker_truncated`, `captured_bytes`, `stdout_truncated`,
  `stdout_worker_truncated`, `stdout_captured_bytes`, `stderr_truncated`,
  `stderr_worker_truncated`, `stderr_captured_bytes`, `duration_ms`, `waited_ms`,
  `task_time_sum_ms`, `machines`, `error`, `artifacts`, optional `warning`/`verify`) or a
  non-terminal/timed-out state (`PendingTaskStatus` with `timed_out=True` when polling expires).
- **`client.cancel(task_id: str, *, rpc_timeout: float | None = None) -> CancelResult`**
  Calls MCP tool `cancel` and returns `CancelResult(task_id, cancelled)`.
- **`client.shard(...) -> dict[str, Any]`** (initial typed wrapper optional) / **`client.call_tool(name: str, arguments: dict[str, Any] | None = None, *, rpc_timeout: float | None = None) -> dict[str, Any]`**
  Escape hatch returning parsed JSON payload for extended or newly added MCP tools (`shard`,
  `doctor`, `workspaces`) without blocking on a new SDK release.

#### D2.2: Error mapping to MCP protocol and tool errors

All SDK exceptions inherit from `OxideSwarmError` and map 1:1 from child-process exit status,
JSON-RPC error codes in `crates/cli/src/mcp.rs`, or MCP `"isError": true` tool payloads:

| Exception | Trigger from `oxideswarm mcp` | Key attributes |
|---|---|---|
| `StartupAuthError` | Child exits during `connect()` with code `6` (remote/`auto` master without cluster secret) | `returncode` (`6`), `stderr_tail` |
| `ProcessExitedError` | Unexpected EOF or non-zero exit (other than startup code `6`) before clean `close()` | `returncode`, `stderr_tail` |
| `ProtocolError` | Malformed Content-Length/JSON frame, or JSON-RPC error object (`-32700` `PARSE_ERROR`, `-32600` `INVALID_REQUEST`, `-32601` `METHOD_NOT_FOUND`, `-32602` `INVALID_PARAMS`, `-32603` `INTERNAL_ERROR`) | `code`, `rpc_message`, `request_id`, `is_invalid_params`, `is_method_not_found` |
| `ToolError` | MCP `tools/call` returns `CallToolResult` with `"isError": true` (`crates/cli/src/mcp.rs`): failed/timed-out/cancelled task, path-confinement refusal, `verify` mismatch, or `matrix`/`shard` `any_failed` | `tool_name`, `message`, `payload`, `exit_code`, `timed_out` |
| `ClientTimeoutError` | Local client read deadline (`rpc_timeout`) expired before matching JSON-RPC `id` arrived | `method`, `request_id`, `timeout_secs` |

Mapping notes:

- Transport and schema mistakes (for example, calling an older `oxideswarm mcp` lacking a tool,
  `-32601`, or omitting a required schema argument, `-32602`) raise `ProtocolError`, never
  `ToolError`, so callers can branch cleanly between client/server mismatch and remote task failure.
- When `wait=False` (or when `submit(..., wait=True)` hits `wait_secs` cleanly without `"isError": true`),
  the non-terminal `SubmittedTask` / `TimedOutSubmit` / `PendingTaskStatus` dataclass is returned
  rather than raising `ToolError`. When `wait=True` returns `"isError": true` (such as non-zero
  task failure or `"verify"` failure), `ToolError` preserves both the human summary (`message`) and
  the structured `payload` JSON when present.

#### D2.3: Timeout hierarchy

The Python client never silently hangs on a blocking `submit`/`task_result`/`shard` call; client
and server deadlines layer cleanly onto the constants in `crates/cli/src/mcp.rs` and
`crates/cli/src/mcp/*.rs`:

| Layer | Where enforced | Server / SDK default | Purpose |
|---|---|---|---|
| `timeout_secs` | Worker task execution (`submit`, `shard`, `task_result`) | `submit`: `60` (`1800` with `workspace`); `shard`: `300` (`1800` with `build_once`) | Bounds how long the remote task or shard is allowed to run before worker timeout |
| `wait_secs` | Server wait loop inside `oxideswarm mcp` (`DEFAULT_WAIT_MARGIN_SECS = 5`) | `submit`: `timeout_secs + 5`; `submit(matrix)`: `max(1, cells) * max(1, timeout_secs) + 5`; `shard`: `max(1, builders + shards) * max(1, timeout_secs) + 5` | Bounds how long the `tools/call` RPC blocks waiting for completion when `wait=True` |
| `rpc_timeout` | Client `readline()` deadline around a single JSON-RPC request | If `rpc_timeout` omitted: `max(wait_secs, timeout_secs) + 15.0` when `wait=True`, else `default_rpc_timeout` (`30.0`) | Fails fast with `ClientTimeoutError` if the MCP subprocess stalls or stops responding; sends `notifications/cancelled` best-effort on expiration |
| `shutdown_timeout` | Client `close()` / `__exit__` cleanup | `5.0` seconds | Closes child `stdin` and waits for EOF before escalating to `terminate()` / `kill()` |

### D3: Versioning and forward compatibility

- **Separate SDK SemVer (`0.1.0` -> `1.0.0`):** `oxideswarm-sdk` versions independently of
  `oxideswarm` crate versions and `PROTOCOL_VERSION_CURRENT`.
- **Additive JSON tolerance:** Every result dataclass stores unknown JSON keys returned by newer
  `oxideswarm mcp` versions in an `extra: dict[str, Any]` field rather than failing deserialization.
- **Deprecation rule:** Removing or renaming a typed field, parameter, or method on a `1.x` SDK
  interface requires a `DeprecationWarning` for at least two minor releases (`1.y` -> `1.(y+2)`).
- **Schema stability contract:** A Rust CI schema snapshot test (matching `crates/cli/src/mcp.rs`
  tool names and response keys) guards against accidental field renames across internal protocol
  upgrades.

### D4: Client cancellation and progress

- If a Python caller passes `rpc_timeout` and cancels or times out locally while `submit(..., wait=True)`
  or `task_result(..., wait=True)` is in flight, the SDK sends `{"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": <id>}}`
  so the Rust server cancels the remote task cleanly ([design 0012](0012-mcp-concurrent-deadlines-and-cancel.md)).
- Incoming `notifications/progress` frames with a matching `progressToken` invoke the caller's
  `on_progress(ProgressEvent(progress, total, message))` callback on a best-effort basis without
  blocking the `stdout` reader thread on user exceptions.

### D5: Repository layout

Planned under `sdk/python/`:

- `sdk/python/pyproject.toml` (PEP 621 metadata, `requires-python = ">=3.10"`, zero dependencies)
- `sdk/python/src/oxideswarm_sdk/__init__.py`, `client.py`, `models.py`, `errors.py`, `transport.py`
- `sdk/python/tests/` (`unittest` suite runnable via `python -m unittest` and CI conformance job)

### D6: Open decisions before implementation (`ECO-6` step 2)

| Decision | Options | Recommended default |
|---|---|---|
| Concurrency model | Sync thread-safe client first vs `asyncio` primary | Sync context manager first (`asyncio` thin wrapper later if needed) |
| Package path | `sdk/python/` vs `crates/cli/...` | `sdk/python/` at repo root (keeps pure-Python packaging isolated from Cargo) |
| Scope of typed `shard`/`doctor`/`workspaces` | Defer to step 3 vs bundle in step 1 | Typed `status`/`workers`/`submit`/`task_result`/`cancel` in step 2; `call_tool()` covers `shard`/`doctor`/`workspaces` until step 3 |

## Compatibility

- **Wire format:** Zero change to `PROTOCOL_VERSION_CURRENT`, `ClientMessage`, or `ClientResponse`.
- **Mixed versions:** Because `oxideswarm mcp` translates MCP JSON arguments into the cluster's
  wire messages, the SDK works transparently across protocol bumps as long as `oxideswarm` matches
  the cluster's one-version window ([design 0083](0083-one-version-window.md)).
- **OS support:** Works identically on Linux, macOS, and Windows (avoiding shell wrappers by passing
  `subprocess.Popen` argument lists directly).

## Security

- **Credentials:** The Python SDK never reads or transmits cluster secrets or OXS-AUTH v3 keys
  directly; `oxideswarm mcp` enforces secret resolution, `--insecure` refusal (exit code `6`), and
  private file permissions.
- **Path confinement:** `files`, `workspace.sync_dir`, and `output_dir` remain validated inside
  `cwd` (no `..`, no symlinks) by `crates/cli/src/mcp/submit.rs`.
- **Stdout isolation:** `oxideswarm mcp` writes only `\n`-delimited JSON-RPC frames to `stdout`;
  unexpected non-JSON lines fail fast with `ProtocolError` rather than attempting shell/eval parsing.
- **Command construction:** Never uses `shell=True`; all arguments pass verbatim as `argv` lists.

## Test plan (Planned for step 2 implementation)

1. **Unit tests (`sdk/python/tests/`):** Mock stdio transport testing JSON-RPC framing, `id`
   demultiplexing under concurrent calls, `notifications/cancelled` emission on local timeout, exit
   code `6` -> `StartupAuthError`, unknown-field preservation in `extra`, and `isError: true` ->
   `ToolError`.
2. **Integration / conformance tests:** Live Python test starting a local `oxideswarm master` +
   loopback `oxideswarm worker`, exercising `OxideSwarmClient` end-to-end across `status()`,
   `workers()`, `submit(wait=True)`, `submit(wait=False)` + `task_result()`, and `cancel()`.
3. **CI gate (`ECO-6` acceptance criterion):** Run the conformance test in CI against the built
   `oxideswarm` binary on Linux, macOS, and Windows so internal wire protocol bumps cannot silently
   break the SDK contract.

## Work items

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| `ECO-6a` | Design record for Python SDK over `oxideswarm mcp` | `docs/design/0115-python-client-sdk-over-mcp.md`, `docs/README.md`, `docs/BACKLOG.md` | Design record reviewed and merged | Partial (this PR) |
| `ECO-6b` | `oxideswarm-sdk` pure-stdlib Python package (`status`, `workers`, `submit`, `task_result`, `cancel`) + unit tests | `sdk/python/**` | All unit checks pass on Linux/macOS/Windows | Planned |
| `ECO-6c` | Master + `oxideswarm mcp` conformance test + CI step | `sdk/python/tests/`, `.github/workflows/ci.yml` | Conformance suite passes in CI against built binary | Planned |
| `ECO-6d` | Second language SDK (or typed `shard`/`doctor`/`workspaces` + schema snapshot gate per `Q10`) | Open (step 3) | Second SDK + shared schema conformance pass in CI | Planned |

## Status log

- `2026-12-01`: Claimed `design 0115` and opened draft design record PR for `ECO-6` step 1 (docs only, per coordinator addendum).
- `2026-12-02`: Rebased/merged onto `master` (`f1ecfb11`) and expanded `D2` with method signatures (`D2.1`), concrete MCP JSON-RPC / `isError` exception mapping (`D2.2`), and the 4-layer timeout hierarchy (`D2.3`) for `ECO-6` step 2 (docs only).
- `2026-12-02`: Merged `origin/master` (`4a70be66`), marked PR #518 Ready, and logged the three `D6` open decisions as owner proposals in `DAILY_2026-12-02.md`.
