# 0109: Live output streaming, `logs`, and MCP tasks (`AX-3`: `AX-3a` and `AX-3b`)

Status: Accepted (`Q55 = Yes`, `Q117`, `Q118` decided by the owner on 2026-12-12)
Created: 2026-11-24    Updated: 2026-12-13

## Summary

Per owner decisions **Q55**, **Q117**, and **Q118** (`2026-12-12`, [ROADMAP.md](../ROADMAP.md)), `AX-3` splits into two independently shippable parts under this single design record (no new design number):

1. **`AX-3a` (MCP `2026-07-28` tasks + negotiation + `Q55` synchronous fallback; no wire change; may ship in `0.4.x`):**
   - Adds MCP `2026-07-28` negotiation (`io.modelcontextprotocol/tasks`: `tasks/get`, `tasks/result`, `tasks/cancel`, `tasks/list`, and task-augmented `tools/call` for `submit`) while preserving `"2024-11-05"` (`tests/mcp_server_e2e.rs`) and the synchronous tool path with progress notifications plus bounded `wait_ms` polling (**Q55 = Yes**).
   - Backed exclusively by existing master RPCs (`SubmitTask`, `GetTaskStatus`, `GetTaskResult`, `CancelTask`) and session state in `crates/cli/src/mcp/`. Makes **zero** grid wire-protocol, `Task::extensions`, or `wire_layout.txt` changes.
2. **`AX-3b` (Live `stdout`/`stderr` streaming, `oxideswarm logs`, `TaskOutputBroker`, and MCP live `tail` / `task_logs`; protocol `12`; `0.5.0`):**
   - Adds **opt-in** per-task live `stdout`/`stderr` streaming from executing workers to subscribed CLI and MCP clients, a `crates/master` bounded per-task output ring buffer (`TaskOutputBroker`) backing `oxideswarm submit --wait --follow`, `oxideswarm logs <task>`, and live `tail` excerpts (`4 KiB` / `80` lines) in MCP `tasks/get`, `task_logs`, and `Q55` `wait_ms` responses.
   - Targets **`0.5.0`** on the **protocol `12`** release train (design `0123`, PR `#668`; `PROTOCOL_VERSION_CURRENT = 12`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 11`, [design 0076](0076-protocol-compatibility-and-release-train.md)), merging **only** inside the `0.5.0` 48-hour release window alongside `#668` and `CACHE-1` (`#412`) per **Q117**.

## Context

- Today (`v0.4.9`, protocol `11`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 10`), a client receives a task's output only inside `WorkerMessage::TaskResult` (`crates/core/src/protocol.rs`) once execution finishes, while `WorkerMessage::TaskProgress` carries only `TaskStatus`.
- Worker process supervision (`crates/worker/src/runner.rs` and `crates/worker/src/runner/capture.rs`) collects child `stdout` and `stderr` with `StreamCapture` up to `DEFAULT_MAX_OUTPUT_BYTES` (`10 MiB` per stream) using head-and-tail capture and midpoint truncation ([design 0022](0022-head-and-tail-stream-capture.md)), keeping child stdio piped with `CREATE_NO_WINDOW` on Windows ([design 0108](0108-windows-tasks-without-console-windows.md), `TEST-88`).
- `crates/core/src/lib.rs` enforces the twin-mirror rule across `crates/core/src/protocol/{worker_master_mirrors,client_msg_mirrors,client_resp_mirrors}.rs` (`Human*` and `Binary*` mirrors plus all four `From` conversions per public enum), and `crates/core/src/wire_layout_tests.rs` + `crates/core/src/window_tests.rs` lock positional bincode variant indices against `crates/core/tests/data/wire_layout.txt` and `wire_layout_previous.txt`.
- [Design 0082](0082-task-extension-slot.md) (`Task::extensions`, `EXTENSION_REGISTRY` in `crates/core/src/task/extension.rs`) reserves extensible per-task flags without adding new positional fields to `Task`.
- `MCP_PROTOCOL_VERSION` in `crates/cli/src/mcp.rs` is `"2024-11-05"`, tested end-to-end by `tests/mcp_server_e2e.rs`, with MCP tool annotations on every tool in `tools/list` (`#684`). The CLI (`crates/cli/src/cli_app.rs` / `crates/cli/src/cli_app/submit.rs`) has `--wait: bool` (no `--detach` flag) and no `--follow` flag or `logs` subcommand.
- Protocol `11` shipped in `v0.4.9` (`2026-12-08`, [design 0098](0098-protocol-11-train.md)). Under **Q101** (`2026-11-26`), **Q117** (`2026-12-08` / `2026-12-12`), and **Q118** (`2026-12-12`), `0.5.0` carries `AX-3b` and `CACHE-1` on **protocol `12`** (design `0123`, `#668`), while `AX-3a` decouples MCP `2026-07-28` tasks and `Q55` so MCP clients benefit in `0.4.x` with no wire change. Language-model serving moves to `0.6.0`, and `TEAM-6`, `TEAM-7`, `NET-10`, and `ECO-9` are parked until after `0.5.0` (**Q118**).
- [Design 0064](0064-research-of-2026-11-13-and-route.md) (`D2`) raised **Q55** because two coding agents used by the owner do not yet implement the MCP `2026-07-28` tasks extension; the owner decided **Q55 = Yes** on `2026-12-12`.

## Goals

- **G1 (`AX-3a`, `0.4.x`, no wire change):** Upgrade the MCP server to negotiate `"2026-07-28"` (`io.modelcontextprotocol/tasks`) alongside `"2024-11-05"`, keep the synchronous tool path with progress notifications and bounded `wait_ms` polling (**Q55 = Yes**), preserve `tests/mcp_server_e2e.rs` and MCP tool annotations (`#684`), and keep `PROTOCOL_VERSION_CURRENT` and `wire_layout.txt` untouched.
- **G2 (`AX-3b`, `0.5.0`, protocol `12`):** Stream opt-in live `stdout` and `stderr` chunks from workers to subscribed CLI and MCP clients while a task is still running, enabling early inspection and cancellation (`cancel`) before completion, without adding streaming overhead to unfollowed batch/matrix/sharded tasks.
- **G3 (`AX-3b`):** Preserve [design 0022](0022-head-and-tail-stream-capture.md) final `TaskResult` head-and-tail output byte-for-byte regardless of live streaming or subscriber backpressure, and never let chatty live output delay `TaskResult`, `Checkpoint`, or `BlobRequest` on QUIC `STREAM_DATA`.
- **G4 (`AX-3b`):** Enforce bounded worker queues and bounded master memory (`per-task` and global ring buffers, coupled with `TaskQueue` eviction) so chatty tasks or slow subscribers can never OOM a worker/master or stall child pipe draining.
- **G5 (`AX-3b`):** Ship cleanly on the **`0.5.0` protocol `12`** release train following [design 0076](0076-protocol-compatibility-and-release-train.md), [design 0082](0082-task-extension-slot.md), [design 0083](0083-one-version-window.md), and design `0123` (`#668`, `PROTOCOL_VERSION_CURRENT = 12`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 11`, `v0.4.9` in `wire_layout_previous.txt`).

## Non-goals

- Merging any protocol `12` wire change or `AX-3b` live-output code before the `0.5.0` 48-hour release window opens (**Q117**).
- Guaranteeing lossless unbounded live output retention across arbitrary disconnections (`TaskResult` head/tail remains the bounded durable record; live buffers intentionally drop/overwrite oldest chunks under congestion or memory pressure).
- Streaming binary output artifacts or interactive stdin / PTY allocation (`--attach` / ConPTY) over the grid wire protocol (`CREATE_NO_WINDOW` piped stdio stays preserved).
- Breaking compatibility with the one-version window (`PROTOCOL_VERSION_MIN_COMPATIBLE = 11`, `v0.4.9` peers on a `0.5.0` master).

## Design

### Part A — `AX-3a`: MCP `2026-07-28` tasks, protocol negotiation, and `Q55` fallback (`0.4.x`, no wire change)

`AX-3a` lives entirely in `crates/cli/src/mcp.rs`, `crates/cli/src/mcp/**`, `crates/cli/tests/mcp_*`, and `tests/mcp_server_e2e.rs` (plus `docs/reference.md`). It touches **no** `crates/core` protocol constants, wire enums, mirrors, or `EXTENSION_REGISTRY` entries, so `wire_layout_tests` and `window_tests` pass unchanged.

#### D1 (`AX-3a`): MCP `initialize` negotiation and `2024-11-05` compatibility

- Define `SUPPORTED_MCP_VERSIONS = ["2026-07-28", "2024-11-05"]` (`MCP_TASKS_PROTOCOL_VERSION = "2026-07-28"`, `LEGACY_MCP_PROTOCOL_VERSION = "2024-11-05"`).
- During `initialize`:
  - When the client requests `"protocolVersion": "2026-07-28"` **and** declares non-null `"capabilities": { "tasks": ... }` (`io.modelcontextprotocol/tasks`), reply with `"protocolVersion": "2026-07-28"` and:
    ```json
    "capabilities": {
      "tools": {},
      "tasks": {
        "list": {},
        "cancel": {},
        "requests": { "tools": { "call": {} } }
      }
    }
    ```
  - Otherwise (`"2024-11-05"`, missing `capabilities.tasks`, or older/unknown version), reply with `"protocolVersion": "2024-11-05"` and `"capabilities": { "tools": {} }`, keeping existing clients and `tests/mcp_server_e2e.rs` working unmodified.
- Preserve MCP tool annotations (`ToolAnnotations` on every tool in `tools/list`, `#684`) across both negotiated protocol versions.

#### D2 (`AX-3a`): `io.modelcontextprotocol/tasks` lifecycle over existing master RPCs

- **Task-augmented `tools/call`:** When a `2026-07-28` tasks-capable client calls `tools/call` for `submit` with a `task` request parameter, `oxideswarm mcp` submits asynchronously via `ClientMessage::SubmitTask { wait: false, .. }`, records the returned `TaskId` in `McpState`'s bounded session task table, and returns the MCP `CreateTaskResult` carrying `taskId = <TaskId UUID>`, initial status (`"working"`), and poll interval hint.
- **JSON-RPC task methods:**
  - `tasks/get { taskId }`: queries `ClientMessage::GetTaskStatus { task_id }` and maps OxideSwarm `TaskStatus` to MCP task status (`Queued | Assigned | Running | Retried` -> `"working"`, `Completed` -> `"completed"`, `Failed | TimedOut` -> `"failed"`, `Cancelled` -> `"cancelled"`).
  - `tasks/result { taskId }`: queries `ClientMessage::GetTaskResult { task_id }` (blocking or returning current status when still working per the MCP tasks spec) and formats the completed `TaskResult` with the existing `format_completed_task_result_with_start` / `truncate_stream_for_llm` helper (honoring `output_dir` confinement and `max_output_bytes`).
  - `tasks/cancel { taskId }`: sends `ClientMessage::CancelTask { task_id }` (reusing the retry-safe `cancel` path) and returns the updated MCP task record.
  - `tasks/list`: lists task IDs tracked in `McpState` for the current MCP session (bounded; never scans unbounded global master history) with their current mapped statuses.
- **Security & bounds:** Reject malformed UUIDs (`INVALID_PARAMS`), cap session-tracked task metadata entries (matching existing `McpState` eviction), and keep raw child bytes strictly out of MCP stdout (`lossy UTF-8` JSON-RPC escaping and `truncate_stream_for_llm`).

#### D3 (`AX-3a`): `Q55 = Yes` synchronous fallback and bounded `wait_ms`

- Decided **Yes** by the owner on `2026-12-12` ([design 0064](0064-research-of-2026-11-13-and-route.md) D2):
  - The synchronous `submit`, `shard`, `task_result`, and `cancel` tool paths with MCP `notifications/progress` remain supported for every client that does not declare `capabilities.tasks`.
  - Add bounded `wait_ms` to `submit` and `task_result` (`DEFAULT_Q55_WAIT_MS = 30_000` ms when a bounded wait slice is requested, `MAX_Q55_WAIT_MS = 120_000` ms; values outside `1..=120_000` fail argument validation).
  - If the task is still active when the `wait_ms` slice expires, return `{ task_id, status: "running", timed_out: true, ... }` promptly so agent tool calls never hit short MCP client timeouts; the caller polls via `task_result { task_id, wait: true, wait_ms }` or stops the worker process tree via `cancel { task_id }`.
  - In **`AX-3a` (`0.4.x`, no wire change)**, running `wait_ms` slices return status metadata without live stdout/stderr chunks (final stdout/stderr arrives on completion via `GetTaskResult`). Once **`AX-3b` (`0.5.0`, protocol `12`)** lands, `tasks/get`, `submit`/`task_result` running `wait_ms` slices, and the `task_logs` tool attach live `tail` excerpts (`DEFAULT_Q55_TAIL_BYTES = 4 KiB`, `DEFAULT_Q55_TAIL_LINES = 80` lines) from `TaskOutputBroker`.

---

### Part B — `AX-3b`: Live output streaming, `oxideswarm logs`, and MCP live tail (`0.5.0`, protocol `12`)

#### D4 (`AX-3b`): Per-task opt-in extension, wire format, mirrors, capability bit, and protocol `12` train

1. **Per-task opt-in via [design 0082](0082-task-extension-slot.md) `Task::extensions` (`crates/core/src/task/extension.rs`):**
   - Streaming is **opt-in per task** (default **off** so unfollowed batch, matrix, and sharded jobs pay zero chunk-framing or broker overhead).
   - Register one non-critical worker-scoped task extension in `EXTENSION_REGISTRY` (`crates/core/src/task/extension.rs`):
     - `id`: **`3`** (`LIVE_OUTPUT_EXTENSION_ID = 3`; id `1` is allocated to `CACHE-1` `action-cache` and id `2` is reserved for `TOOL-2` `tool-packs`).
     - `name`: `"live-output"`
     - `list`: `ExtensionList::Task`
     - `critical`: `false` (non-critical: older `v11` / `v0.4.9` workers simply omit live streaming and `Task::for_peer(11)` round-trips stay clean)
     - `scope`: `ExtensionScope::Worker`
     - `decode`: accepts strictly `[0x01]` (`bytes == &[1]`); rejects empty or multi-byte payloads.
   - `submit --follow` (and MCP calls requesting live output) attach the `"live-output"` extension (`bytes: vec![0x01]`) to `Task::extensions`.
   - Workers emit `TaskOutputChunk` **only** when **both** conditions hold: (a) the accepted session negotiated `ProtocolCapabilities::LIVE_OUTPUT` on `RegisterAck` with `protocol_version >= 12`, **and** (b) the assigned `Task` carries `"live-output"`.
2. **New stream discriminator (`crates/core/src/protocol.rs`):**
   ```rust
   #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
   pub enum OutputStream {
       Stdout,
       Stderr,
   }
   ```
3. **Additive tail variants on protocol `12` (appended after all `v11` / `v0.4.9` variants, coordinated across the protocol `12` train — `#668` design `0123`, `AX-3b` `#516`, and `CACHE-1` `#412` — so positional bincode indices never collide):**
   - `WorkerMessage` (appended after `ResumeSession`):
     ```rust
     /// Incremental live stdout/stderr chunk emitted by a worker during task execution (`AX-3b`).
     TaskOutputChunk {
         worker_id: Uuid,
         task_id: TaskId,
         stream: OutputStream,
         seq: u64,
         bytes: TaskBytes,
     },
     ```
     Update `WorkerMessage::name()` and `WorkerMessage::worker_id()` (`crates/core/src/protocol.rs`) to handle `TaskOutputChunk`.
   - `ClientMessage` (appended after `ReleaseWorkerId`):
     ```rust
     /// Request buffered and optional live output chunks for a running or recently finished task.
     SubscribeTaskOutput {
         task_id: TaskId,
         after_seq: Option<u64>,
         follow: bool,
     },
     ```
   - `ClientResponse` (appended after `WorkerIdReleased`):
     ```rust
     /// One buffered or live chunk in reply to `ClientMessage::SubscribeTaskOutput`.
     TaskOutputChunk {
         task_id: TaskId,
         stream: OutputStream,
         /// Master-monotonic broker sequence across task retries/failover (1, 2, ...).
         seq: u64,
         /// Attempt-scoped retry epoch starting at 1 so clients can render attempt transitions.
         attempt: u32,
         dropped_bytes: u64,
         bytes: TaskBytes,
     },
     /// Marks the end of a `SubscribeTaskOutput` stream (replay finished or task reached terminal state).
     TaskOutputEnd {
         task_id: TaskId,
         dropped_bytes: u64,
         terminal_status: Option<TaskStatus>,
     },
     ```
4. **Mirror enums, `protocol_version`, and `From` implementations (`crates/core/src/lib.rs` & [design 0083](0083-one-version-window.md)):**
   - Append the identical variants at the exact tail indices of BOTH `Human*` (`serde` JSON) and `Binary*` (positional bincode) mirror enums across:
     - `crates/core/src/protocol/worker_master_mirrors.rs` (`HumanWorkerMessage` / `BinaryWorkerMessage` + all four `From` impls)
     - `crates/core/src/protocol/client_msg_mirrors.rs` (`HumanClientMessage` / `BinaryClientMessage` + all four `From` impls + `protocol_version: u32` field and `from_client_message` / `protocol_version()` match arms)
     - `crates/core/src/protocol/client_resp_mirrors.rs` (`HumanClientResponse` / `BinaryClientResponse` + all four `From` impls + `protocol_version: u32` field and `from_client_response` / `protocol_version()` / `is_error()` match arms)
5. **Capability bit (`crates/core/src/protocol.rs`):**
   - Allocate the next unused flag bit after `TREE_V2` (`1 << 13`):
     ```rust
     /// Live task stdout/stderr chunk streaming (`WorkerMessage::TaskOutputChunk`, `AX-3b`).
     pub const LIVE_OUTPUT: Self = Self(1 << 14);
     ```
   - Include `Self::LIVE_OUTPUT.0` in `ProtocolCapabilities::all_supported()`.
6. **Protocol version `12` & post-decode chunk bound:**
   - Built on `#668` (design `0123`, `PROTOCOL_VERSION_CURRENT = 12`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 11`, `PREVIOUS = 11` / `v0.4.9`).
   - Bound each chunk payload at `MAX_LIVE_OUTPUT_CHUNK_BYTES = 16 * 1024` (`16 KiB`), well below `MAX_FRAME_SIZE`. As documented in [design 0082](0082-task-extension-slot.md) (`S1`), length bounds inside `TaskBytes` are checked **post-decode / pre-buffer** immediately after bincode/JSON frame decode: any worker frame with `bytes.len() > MAX_LIVE_OUTPUT_CHUNK_BYTES` is rejected as a protocol violation that drops/closes the offending worker session (and logs at `warn!`).

#### D5 (`AX-3b`): Worker live chunk tee & QUIC `STREAM_DATA` head-of-line isolation

- Inside `crates/worker/src/runner/capture.rs`, the pipe-reader loop that feeds `StreamCapture` (`DEFAULT_MAX_OUTPUT_BYTES = 10 MiB` head/tail with midpoint notice per [design 0022](0022-head-and-tail-stream-capture.md)) adds an optional non-blocking live-chunk tee sink (`Option<LiveOutputSink>`), enabled **only** when both `LIVE_OUTPUT` is negotiated and `"live-output"` is present in `Task::extensions`.
- For each stdout and stderr read:
  1. Update `StreamCapture` synchronously first so final `TaskResult.stdout` and `TaskResult.stderr` remain byte-for-byte invariant.
  2. Append bytes to a per-stream `16 KiB` staging buffer, flushing to a dedicated per-task bounded channel (`LIVE_QUEUE_CAPACITY = 64` chunks, max `1 MiB` queued per task) whenever a newline (`\n`) arrives, `staging.len() >= 16 KiB`, or `LIVE_FLUSH_INTERVAL = 100 ms` elapses.
  3. **Non-blocking tee:** the pipe reader always uses `try_send` — never `.await` — so backpressure never stalls child pipe draining.
- **QUIC lane pinning & head-of-line isolation (`crates/worker/src/client/session.rs` & `crates/master/src/session.rs`):**
  - Keep `WorkerMessage::TaskOutputChunk` **off** `Session::data_tx` (`DATA_QUEUE_CAPACITY = 64`, reserved for `TaskProgress`, `TaskResult`, `Checkpoint`, and `BlobRequest`).
  - Route `TaskOutputChunk` into a **separate** bounded low-priority live-output channel on the worker session (`LIVE_SESSION_QUEUE_CAPACITY = 64` chunks) via `try_send` (dropping/coalescing oldest or excess live chunks immediately when full).
  - In the worker's `STREAM_DATA` writer task (`crates/worker/src/client/session.rs`), poll `data_rx` and `live_rx` using `tokio::select! { biased; ... }` so `data_rx` (`TaskResult`, `Checkpoint`, `BlobRequest`, `TaskProgress`) **always** takes strict priority over `live_rx`. On congested or slow relayed QUIC links (e.g. `~0.12 MB/s`), `live_rx` drops/coalesces excess live frames instead of filling `data_tx` or QUIC stream flow-control windows.
  - At task completion, drain only immediately-writable `live_rx` chunks within at most `<= 50 ms`; drop any remaining unsent live chunks immediately rather than holding back `WorkerMessage::TaskResult`.
  - On the master side, `WorkerSession::handle_inbound_message` (`crates/master/src/session.rs`) accepts `WorkerMessage::TaskOutputChunk` **strictly on `LaneKind::Unified | LaneKind::Data`** (never `LaneKind::Control` / heartbeats), and ingests it into `TaskOutputBroker` in O(1) without `.await`ing slow client subscribers and without touching `PendingDataBuffer` / `DATA_LANE_WRITE_TIMEOUT`.
- **Line endings & Windows pipe block-buffering:**
  - `\r\n` flushes cleanly on `\n`, and `\r`-only progress lines rely on `LIVE_FLUSH_INTERVAL = 100 ms`.
  - Because Windows worker tasks run with piped stdio and `CREATE_NO_WINDOW` (no console/PTY per [design 0108](0108-windows-tasks-without-console-windows.md)), MSVC CRT `stdio`, Python, and Rust `BufWriter` block-buffer stdout (typically `4 KiB`) on pipes. Document this explicitly in `docs/reference.md` and ensure the `AX-3b` E2E test flushes stdout after line 1 so Windows does not block-buffer until process exit.

#### D6 (`AX-3b`): Master bounded output broker, `TaskQueue` budget coupling, and retry monotonicity

- Introduce `TaskOutputBroker` (`crates/master/src/output_broker.rs`, owned alongside `TaskQueue` / `WaiterMap` in `crates/master`) storing chunks as zero-copy `Bytes` / `TaskBytes` (`Bytes::clone` to subscribers so fan-out never copies payload buffers):
  - **Per-task buffer cap:** `256 KiB` (`DEFAULT_TASK_LIVE_BUFFER_BYTES`). Evicts oldest chunks from the front and accumulates `dropped_bytes: u64`.
  - **Global broker budget (`32 MiB`, additive on top of `TaskQueue` caps):** `DEFAULT_GLOBAL_LIVE_BUFFER_BYTES = 32 MiB`, tunable via CLI flag `--max-live-output-mb <N>` / env `OXIDESWARM_MAX_LIVE_OUTPUT_MB` (`0` disables live buffering; documented in `docs/reference.md`). This `32 MiB` budget is accounted explicitly **on top of** `TaskQueue`'s `DEFAULT_MAX_ACTIVE_BYTES = 256 MiB` (`--max-active-mb`) and `DEFAULT_MAX_TERMINAL_BYTES = 256 MiB` (`--max-retained-mb`) + `DEFAULT_MAX_HOT_TERMINAL_BYTES = 4 MiB` cold spill (`crates/master/src/cold_results.rs`). Under pressure, evict terminal task buffers first, then least-recently-updated active buffers.
  - **Per-task & global subscriber caps:** cap at `16` concurrent subscribers per task, **`256` active subscribers globally** (`DEFAULT_MAX_GLOBAL_LOG_SUBSCRIBERS`), and `64` queued frames per subscriber (`mpsc::Sender::try_send`, zero-copy `Bytes::clone`), dropping/closing lagged slow subscribers without blocking `TaskQueue` or `WorkerSession`.
  - **Coupled terminal lifecycle & `TaskQueue` eviction:** when a task reaches a terminal state, `TaskOutputBroker` broadcasts `TaskOutputEnd`, retains the live buffer for at most a brief `30 s` post-completion grace window (so racing `oxideswarm logs` handoffs still work without duplicating `256 MiB` terminal `TaskQueue` retention), **and** `TaskQueue` terminal eviction (`--max-retained-mb` / `--max-retained-tasks`) calls `TaskOutputBroker::remove(task_id)` immediately so a live buffer can never outlive its `TaskQueue` entry. Once released, late `oxideswarm logs <task>` falls back transparently to `GetTaskResult`.
- **Master-monotonic `broker_seq` across retries / failover:**
  - Worker `seq` (`1, 2, ...` per attempt) is validated only for per-attempt monotonic drop/gap detection; `TaskOutputBroker` assigns a single master-monotonic `broker_seq` (`1, 2, ...`) per `TaskId` across all execution attempts (`attempt: 1, 2, ...`), incrementing cleanly even if attempt `1` disconnects and attempt `2` starts on another worker from `worker_seq = 1`.
  - `SubscribeTaskOutput { task_id, after_seq, follow }` filters on `chunk.seq > after_seq.unwrap_or(0)` using `broker_seq`, so attempt `2` output is never dropped on failover/retry. When `attempt` increments, CLI `--follow` / `logs` may optionally emit a short boundary notice to `stderr`.
- **Master session auth, connection lifecycle & RBAC:**
  - `WorkerSession` authorizes every `WorkerMessage::TaskOutputChunk` strictly from the TLS/OXS-AUTH-verified session `(worker_id, session_id)` owning `task_id`; mismatched or post-terminal chunks are dropped (`warn!` on claimed mismatch).
  - Under OXS-AUTH v3, add `ClientMessage::SubscribeTaskOutput { .. }` to the `member.has_client_role()` match arm of `check_v3_client_message_role` (`crates/master/src/server/handshakes.rs`), matching `GetTaskStatus` and `GetTaskResult` (cluster-scoped client authorization; OxideSwarm has no per-submitter task ACL today).
  - In `handle_client_connection` (`crates/master/src/server/client_and_members.rs`), `ClientMessage::SubscribeTaskOutput` transitions that dedicated client connection into a multi-frame streaming loop sending `ClientResponse::TaskOutputChunk*` -> `ClientResponse::TaskOutputEnd` and then closing cleanly (or terminating early on client disconnect, write timeout, `shutdown_rx`, or OXS-AUTH v3 `MemberConnections` revocation disconnect per `handshakes.rs`). `ClientMessage::SubmitTask { wait: true }` retains its existing single-response semantics on its own connection.

#### D7 (`AX-3b`): CLI (`submit --wait --follow`, `oxideswarm logs <task>`) and MCP live-tail hookup

- **Flags & `clap` validation (`crates/cli/src/cli_app.rs` & `crates/cli/src/cli_app/submit.rs`):**
  - `SubmitArgs` adds `--follow: bool`, which implies `--wait` (matching `--matrix` in [design 0101](0101-matrix-fanout.md) D1) and conflicts with `--matrix` and `--verify` (rejected by `clap` with exit code `2`). Note `SubmitArgs` has `--wait: bool` and no `--detach` flag.
- **Race-free streaming submission flow:**
  - When `--follow` is active, CLI attaches `ExtensionInfo` `"live-output"` (`id = 3`, `[0x01]`), issues `ClientMessage::SubmitTask { wait: false, .. }` **first** to obtain `ClientResponse::TaskSubmitted { task_id }`, then opens the dedicated companion `SubscribeTaskOutput { task_id, after_seq: None, follow: true }` stream while waiting for completion / `GetTaskResult` (and downloading `--output` files). This eliminates any client-side `task_id` admission race against `SubscribeTaskOutput`.
- **Stream formatting & UTF-8 rules:**
  - In raw mode, write `OutputStream::Stdout` bytes verbatim to local `stdout` and `OutputStream::Stderr` bytes verbatim to local `stderr` (emitting at most one `stderr` notice if `dropped_bytes > 0` or `attempt > 1`). Avoid re-printing `TaskResult` raw `stdout`/`stderr` at exit if streaming completed cleanly without drops.
  - In `--json` mode and MCP JSON-RPC text payloads, decode non-UTF-8 sequences / split multi-byte sequences at `16 KiB` chunk boundaries using `String::from_utf8_lossy` (buffering trailing incomplete UTF-8 sequences `<= 3` bytes until the next chunk or stream end) rather than failing JSON serialization.
  - Document `Ctrl+C` semantics cleanly: `Ctrl+C` during `oxideswarm submit --wait --follow` sends best-effort `CancelTask` (matching `oxideswarm shard` in `crates/cli/src/cli_app/shard.rs`) and exits `130`, whereas `Ctrl+C` during `oxideswarm logs -f <task>` detaches locally and exits `130` without cancelling the remote task.
- **`oxideswarm logs <TASK_ID>` (`crates/cli/src/cli_app/logs.rs`):**
  - Flags: `<TASK_ID>`, `--follow` / `-f`, `--tail <LINES>` (last `N` buffered lines), `--tail-bytes <BYTES>` (last `N` buffered bytes; mutually exclusive with `--tail`, failing via `clap` with exit code `2`), and `--json`.
  - Streams via `SubscribeTaskOutput` and falls back transparently to `GetTaskResult` when a task ran on a `v11` (`v0.4.9`) worker, omitted `"live-output"`, or aged past live broker eviction.
- **MCP live-tail hookup (`crates/cli/src/mcp/tasks.rs`):**
  - Adds the `task_logs` read-only MCP tool (`readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false`) backed by `SubscribeTaskOutput` (with `GetTaskResult` fallback) and enriches `tasks/get` and `Q55` `wait_ms` running responses with the latest `4 KiB` / `80`-line lossy UTF-8 `tail` excerpt from `TaskOutputBroker`.

## Compatibility

- **`AX-3a` (`0.4.x`, no wire change):**
  - Zero changes to `PROTOCOL_VERSION_CURRENT`, `PROTOCOL_VERSION_MIN_COMPATIBLE`, `wire_layout.txt`, `wire_layout_previous.txt`, or `EXTENSION_REGISTRY`. Existing `0.4.x` masters, workers, and `"2024-11-05"` MCP clients interoperate with no upgrade ordering requirement.
- **`AX-3b` on Protocol `12` Release Train ([design 0076](0076-protocol-compatibility-and-release-train.md) D1, design `0123` / `#668`, `Q117`):**
  - Ships on **`0.5.0`** (`PROTOCOL_VERSION_CURRENT = 12`, `PROTOCOL_VERSION_MIN_COMPATIBLE = 11`). Implementation PR (`#516`) bases on `#668` (`win/protocol-12-train`), states `"wire change"` (protocol `12`), coordinates tail variant indices with `CACHE-1` (`#412`) under design `0123` D1 rule 3, passes `scripts/release_skew.py` (`CI/release skew`) against `v0.4.9` (`v11`), and merges only inside the `0.5.0` 48-hour release window.
- **Clean [design 0083](0083-one-version-window.md) checklist (`AX-3b`):**
  - Gate worker live-output emission strictly on `negotiated.contains(ProtocolCapabilities::LIVE_OUTPUT)` (`RegisterAck.features` bitmask AND `RegisterAck.protocol_version >= 12`) plus the task's `"live-output"` `Task::extensions` entry (do **not** conflate with `master_features::announced(...)` in `RegisterAck.message`). Note that `is_master_echo_acceptable` (`crates/core/src/protocol.rs`, `crates/worker/src/client/session.rs`) already enforces [design 0083](0083-one-version-window.md) D5 during handshake.
  - Because `PROTOCOL_VERSION_MIN_COMPATIBLE = 11` (`v11` / `v0.4.9` worker/client <-> `v12` / `0.5.0` master; `v10` peers refused per design `0123`):
    - Older `v11` (`v0.4.9`) worker + `v12` master: `LIVE_OUTPUT` bit unset + non-critical `"live-output"` extension (`id = 3`) ignored cleanly; `TaskResult` returns normally via `GetTaskResult`.
    - Older `v11` (`v0.4.9`) client + `v12` master: never sends `SubscribeTaskOutput`; master rejects/forbids emitting `TaskOutputChunk`/`TaskOutputEnd` unless solicited on a `v12` `SubscribeTaskOutput` stream.
  - Implementation updates all Design `0083` / design `0123` artifacts:
    - `crates/core/tests/data/wire_layout.txt` (`v12`)
    - `crates/core/tests/data/wire_layout_previous.txt` (pinned verbatim to `v0.4.9` `v11`, checked by `verify_previous_layout_file`)
    - `crates/core/src/window_tests.rs` (`PREVIOUS = 11` and `DIFFERS_FROM_PREVIOUS`)
    - `crates/core/src/protocol/{worker_master_mirrors,client_msg_mirrors,client_resp_mirrors}.rs` (mirrors, `From`, `protocol_version`, `is_error`).
- **On-disk store (`crates/master/src/store.rs`):** `STORE_FORMAT_VERSION` unchanged (`TaskOutputBroker` is intentionally in-memory/ephemeral).

## Security

- **MCP hygiene & annotations (`AX-3a` & `AX-3b`):** Keep raw bytes strictly out of MCP stdout (`lossy UTF-8` JSON-RPC escaping), bound inline payloads with `truncate_stream_for_llm`, enforce `output_dir` confinement, and maintain accurate `ToolAnnotations` on every tool in `tools/list` (hints only, never a security boundary).
- **Peer identity & spoofing (`AX-3b`):** `WorkerSession` authorizes `WorkerMessage::TaskOutputChunk` strictly from the TLS/OXS-AUTH-verified `(worker_id, session_id)` owning `task_id`; body `worker_id` values from another worker or stale session are ignored (`warn!`).
- **OXS-AUTH v3 RBAC & revocation (`AX-3b`):** `SubscribeTaskOutput` uses the same cluster-scoped `member.has_client_role()` check in `check_v3_client_message_role` (`crates/master/src/server/handshakes.rs`) as `GetTaskStatus` and `GetTaskResult` (no per-submitter task ACL exists today), and active `SubscribeTaskOutput` streams terminate immediately on `MemberConnections` revocation.
- **Exhaustion defenses (`AX-3b`):** Post-decode / pre-buffer `MAX_LIVE_OUTPUT_CHUNK_BYTES = 16 KiB` (session closed on violation), `256 KiB` per-task ring cap, `32 MiB` global broker budget coupled to `TaskQueue` eviction, `16`/task + `256` global subscriber caps with `64`-depth zero-copy `try_send`, `LIVE_QUEUE_CAPACITY = 64`, and biased writer prioritization preserving `TaskResult`/`Checkpoint`/`BlobRequest`.
- **Windows console rules (`AX-3b`):** `CREATE_NO_WINDOW` stays enforced on all Windows worker/E2E subprocesses ([design 0108](0108-windows-tasks-without-console-windows.md)).

## Test plan

1. **`AX-3a` (`0.4.x`, no wire change — `crates/cli/tests/mcp_*` & `tests/mcp_server_e2e.rs`):**
   - `initialize` negotiation: `"2026-07-28"` with `capabilities.tasks` enables `tasks` capability; `"2024-11-05"` or missing `capabilities.tasks` stays on `"2024-11-05"` with `{ "tools": {} }`; unmodified `tests/mcp_server_e2e.rs` stays green.
   - `tasks/get`, `tasks/result`, `tasks/cancel`, `tasks/list`, and task-augmented `tools/call` for `submit` end-to-end against a real local master + worker.
   - `Q55` bounded `wait_ms` slice expiration returns running state promptly without hanging, followed by `task_result` completion or `cancel` killing the worker process tree.
   - `cargo test --locked -p rusty_grid_core --lib wire_layout_tests` passes unchanged (proving zero wire change).
2. **`AX-3b` core protocol, extensions & window gates (`crates/core`, protocol `12`):**
   - `Task::extensions` `"live-output"` (`id = 3`) registration & `decode` validation (`[0x01]` valid, invalid lengths/bytes rejected) + `Task::for_peer(11)` round-trip cleanliness.
   - `WireCodec::Bincode` & `WireCodec::Json` round-trips for `TaskOutputChunk`, `SubscribeTaskOutput`, `TaskOutputEnd`, all `From` impls, `window_tests.rs` (`PREVIOUS = 11`, `verify_previous_layout_file`), `wire_layout_tests.rs`, and `CI/release skew` against `v0.4.9` (`v11`).
3. **`AX-3b` worker tee, QUIC priority isolation & Design 0022 invariance (`crates/worker`):**
   - Streaming > `DEFAULT_MAX_OUTPUT_BYTES` matches `StreamCapture` head+tail byte-for-byte; full `live_rx` drops live chunks without blocking pipe EOF or delaying `TaskResult` behind congested `STREAM_DATA`.
4. **`AX-3b` master broker, retry monotonicity, eviction & RBAC (`crates/master`):**
   - `256 KiB` wraparound + `dropped_bytes`, `32 MiB` global eviction, `TaskQueue` terminal eviction coupling, master-monotonic `broker_seq` across task retries (`attempt` 1 -> 2), spoofed `WorkerSession` rejection, `check_v3_client_message_role`, and `MemberConnections` revocation disconnect.
5. **`AX-3b` end-to-end CLI & MCP live tail (`tests/ax3_live_output_e2e.rs`):**
   - Live streaming E2E (flushing stdout line 1 on Windows with `CREATE_NO_WINDOW`) proving `submit --wait --follow` and `oxideswarm logs <task> --follow` observe line 1 before task exit, plus `v11` (`v0.4.9`) worker fallback and MCP `task_logs` + `Q55` live `tail` excerpt verification.
   - `miri` on `rusty_grid_core`, `cargo fmt`, `clippy -D warnings`, `ox-mode test size`, `test_m1_challenger_hygiene.py`.

## Work items

Split per **Q118** (`2026-12-12`): `AX-3a` has no wire change and may ship in `0.4.x`; `AX-3b` targets **`0.5.0`** on **protocol `12`** (design `0123`, `#668`, `Q117`) and merges only inside the `0.5.0` 48-hour window:

| ID | Item | Target | Files | Done when | Status |
|---|---|---|---|---|---|
| **AX-3a** | MCP `2026-07-28` tasks (`io.modelcontextprotocol/tasks`), `initialize` negotiation, and `Q55` synchronous/`wait_ms` fallback (**no wire change**) | `0.4.x` (after `#684`) | `crates/cli/src/mcp.rs`, `crates/cli/src/mcp/{tasks,submit,task_result}.rs`, `crates/cli/tests/mcp_*`, `tests/mcp_server_e2e.rs`, `docs/reference.md` | `2026-07-28` tasks lifecycle and `Q55` bounded `wait_ms` pass E2E; `2024-11-05` suite stays green; `wire_layout_tests` untouched | Planned |
| **AX-3b** | Live `stdout`/`stderr` streaming (`"live-output"` ext `id = 3`, `LIVE_OUTPUT` bit `1 << 14`, protocol `12` wire/mirrors/window), worker biased tee off `Session::data_tx`, master `TaskOutputBroker` + `TaskQueue` eviction coupling + OXS-AUTH v3 RBAC, CLI `submit --wait --follow` & `oxideswarm logs`, and MCP `task_logs` + live `tail` excerpts | `0.5.0` (protocol `12`, `#668` + `#516`) | `crates/core/src/{task/extension,protocol,window_tests,wire_layout_tests}.rs`, `crates/core/src/protocol/*_mirrors.rs`, `crates/core/tests/data/wire_layout.txt`, `crates/worker/src/{runner/capture,runner,client/session}.rs`, `crates/master/src/{output_broker,session,queue,lib}.rs`, `crates/master/src/server/{client_and_members,handshakes}.rs`, `crates/cli/src/cli_app/{submit,logs}.rs`, `crates/cli/src/mcp/tasks.rs`, `tests/ax3_live_output_e2e.rs`, `docs/reference.md`, `DEPLOYMENT.md` | Line 1 observed before task exit on macOS/Linux/Windows; `TaskResult` never blocked by slow `STREAM_DATA`; `release skew` passes against `v0.4.9` (`v11`); MCP live `tail` & `task_logs` pass | Planned (Draft `#516`, holds for `0.5.0` window) |

## Decisions

| ID | Question | Decision | Status |
|---|---|---|---|
| **Q55** | Should `AX-3` also include a long-running MCP call flow for agents that do not support the `2026-07-28` tasks extension (synchronous call with progress plus bounded `wait_ms` on `submit`/`task_result` defaulting to `30_000` ms / max `120_000` ms, returning live `4 KiB` / `80`-line `tail` once `AX-3b` lands, paired with `task_result` polling and process-tree `cancel`), while using `io.modelcontextprotocol/tasks` automatically whenever a client declares it? | **Yes**, decided by the owner on `2026-12-12` ([design 0064](0064-research-of-2026-11-13-and-route.md) D2, [ROADMAP.md](../ROADMAP.md)) | **Decided (Yes)** |
| **Q117** | How does the protocol `12` train run (design `0123`, `#668`)? | **Option A**, decided by the owner on `2026-12-08` and recorded `2026-12-12`: one shared protocol `12` (`CURRENT = 12`, `MIN = 11`, refusing `v0.4.0`..`v0.4.8`); `#668`, `AX-3b` (`#516`), and `CACHE-1` (`#412`) merge only inside the `0.5.0` 48-hour window | **Decided (Option A)** |
| **Q118** | How does `AX-3` split for `0.4.x` vs `0.5.0`? | Decided by the owner on `2026-12-12`: **`AX-3a`** = MCP tasks + `2026-07-28` negotiation + `Q55` synchronous fallback (**no wire change**, may ship in `0.4.x`); **`AX-3b`** = live output streaming, `logs`, and live `tail` on **protocol `12`** (design `0123`), **`0.5.0`** | **Decided** |

## Status log

- 2026-11-24: Draft design record `0109` written (`E-M4`, docs only — zero code merged in `0.4.x`); `Q55` remains open.
- 2026-11-26: Updated against `origin/master` (`034f5725`) and `agent-win` reviews (`2026-11-25` & `2026-11-26`): targeted `0.5.0` / protocol `11` (`Q101`), specified opt-in [design 0082](0082-task-extension-slot.md) `"live-output"` task extension, `Session::data_tx` isolation with `biased` writer priority, `32 MiB` broker accounting coupled with `TaskQueue` eviction, master-monotonic `broker_seq` across retries, `SubscribeTaskOutput` OXS-AUTH v3 lifecycle, [design 0083](0083-one-version-window.md) mirror/previous-layout checklist, Windows pipe-buffering / UTF-8 / `Ctrl+C` semantics, and concrete `Q55` defaults.
- 2026-11-27: Merged `origin/master` (`07caa5ae`), verified `ProtocolCapabilities::LIVE_OUTPUT` (`1 << 14`) against open protocol `11` drafts (`#386`, `#487`, `#412`), finalized cluster-scoped `member.has_client_role()` RBAC, `--follow` (`clap` implies `--wait`, conflicts with `--matrix` and `--verify`), `--tail <LINES>` / `--tail-bytes <BYTES>`, and `Ctrl+C` (`130`) semantics; ready for owner acceptance (`Status: Draft` and `Q55` open until owner decision).
- 2026-12-13: Merged `origin/master` (`0ffe38fd`, post-`v0.4.9` protocol `11`), recorded owner decisions **Q55 = Yes**, **Q117** (protocol `12` / design `0123` / `#668`, `v0.4.9` `v11` baseline, `0.5.0` 48-hour window), and **Q118** (`AX-3a` = MCP `2026-07-28` tasks + negotiation + `Q55` synchronous fallback with zero wire change for `0.4.x`; `AX-3b` = live output streaming, `oxideswarm logs`, `TaskOutputBroker`, and live `tail`/`task_logs` on protocol `12` for `0.5.0`, `"live-output"` extension `id = 3`); marked `Status: Accepted` and dropped `docs/BACKLOG.md` edit from PR `#440` (owned by `agent-win-2` / updated in `#683`).
