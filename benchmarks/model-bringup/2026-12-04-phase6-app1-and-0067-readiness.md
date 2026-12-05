# Phase 6 (`0.6.0`) Research Note: `APP-1` / Two-Machine `R22` Protocol & `design 0067` Codebase Readiness (2026-12-04)

Docs-only Phase 6 preparation note (`ROADMAP.md` "Before 0.6.0 has items", [design 0061](../../docs/design/0061-first-application-model-tunnel.md) D3/`Q98`, [design 0064](../../docs/design/0064-research-of-2026-11-13-and-route.md) D3/`Q54`, [design 0067](../../docs/design/0067-multi-node-llm-serving-and-admission.md) D1–D5/`Q60`–`Q63`). No product code is changed and no unmeasured third-party or estimated performance numbers are claimed.

## 1. Where "Before 0.6.0 has items" stands on `master` (`688ecfeb`)

| Step (`ROADMAP.md`) | Gate / Item | Current status on `master` (`688ecfeb`) | What remains before `0.6.0` code starts |
|---|---|---|---|
| 1. Owner design decisions | `Q41`, `Q54`, `Q60`–`Q63`, `Q98` | **Done** (`2026-11-24`, all defaults accepted; `Q98` runs `APP-1` with a coding agent first while LIVA stays on hold) | Nothing |
| 2. Spike `R21` (Mesh-LLM reading + trial) | `R21` (`Q54`) | **Partial** — Part 1 reading and comparison table merged in `#546` ([2026-12-03-r21-mesh-llm-part1.md](2026-12-03-r21-mesh-llm-part1.md)) and `#550` ([2026-12-02-r21-design-0067-addendum.md](../mesh-llm/2026-12-02-r21-design-0067-addendum.md)) | **Owner Part 2:** install Mesh-LLM outside the grid on two machines (with the security checks in Section 3 below), serve one model, and record `Q54` close/narrow decisions |
| 3. Trial `APP-1` + two-machine `R22` | `APP-1` (`Q40`, `Q41`, `Q98`), `R22` (`Q60`) | **Planned (`APP-1`) / Partial (`R22`)** — `R22` has one single-machine RTX 5060 Ti record (`2026-11-16`, Session 8 of [README.md](README.md)); no two-machine `APP-1` or `R22` record exists yet | **Owner trial:** run Part A (over `ssh -L`), Part B (coding agent edit + mid-answer stop), and two-machine `R22` concurrency sweep (`C = 1, 2, 4, 8, 16, 32`) using Section 2 below |
| 4. Phase 18 backlog activation | `LLM-1`..`LLM-15`, `FEAT-9b` remainder | Phase 18 entered `docs/BACKLOG.md` in `#368` (`Planned \| Out`); `FEAT-9b` is **Partial** (`#512` macOS Metal, `#514` Windows DXGI merged) | Owner promotes surviving items after Steps 2 and 3 and after `0.5.0` (protocol 11, `Q101`) |

## 2. Operator Protocol for Step 3: `APP-1` (`Q98`) + Two-Machine `R22` (`Q60`) + `R14`

This protocol turns [design 0061](../../docs/design/0061-first-application-model-tunnel.md) D3 (`Changed by Q98`) and [design 0067](../../docs/design/0067-multi-node-llm-serving-and-admission.md) D5 into one repeatable sitting between the owner's Mac (client) and GPU desktop (model server), using SSH local forwarding as the stand-in for `LLM-9`.

### Safety rules before starting

- Bind the model server **strictly on loopback** (`--host 127.0.0.1 --port 18080`). Never bind `0.0.0.0` (matches `design 0061` Context and `llama.cpp` `SECURITY.md`).
- Never pass secrets in command lines or record hostnames, usernames, LAN IP addresses, or home-directory paths in the committed trial record.
- Keep both machines on AC power and note whether the network is same-LAN Ethernet, same-LAN Wi-Fi, or cross-network.

### Part A: Encrypted loopback path, streaming check, and two-machine `R22` sweep

1. **Start `llama-server` on loopback on the GPU machine** (with `--metrics` enabled so `llamacpp:requests_processing`, `llamacpp:requests_deferred`, and `llamacpp:n_busy_slots_per_decode` are readable on loopback):

   ```bash
   llama-server \
     --model <LOCAL_GGUF_PATH> \
     --host 127.0.0.1 --port 18080 \
     --metrics \
     --parallel 16 \
     --ctx-size <SAME_CTX_AS_SESSION_8>
   ```

2. **Open the SSH local port forward from the Mac:**

   ```bash
   ssh -N -L 127.0.0.1:18080:127.0.0.1:18080 <GPU_HOST_ALIAS>
   ```

3. **Verify streaming end-to-end with `curl` on the Mac** (confirms SSE chunking survives the forward with zero buffering stalls):

   ```bash
   curl -sS -N http://127.0.0.1:18080/v1/chat/completions \
     -H "Content-Type: application/json" \
     -d '{"model":"local","stream":true,"max_tokens":64,"messages":[{"role":"user","content":"Reply with the numbers 1 to 10."}]}'
   ```

4. **Run the two-machine `R22` sweep from the Mac through `http://127.0.0.1:18080/v1`:**
   - Match Session 8 (`2026-11-16`) parameters: `C = 1, 2, 4, 8, 16, 32`, `3 * C` warm-up requests, `10 * C` measured requests, both `chat` (`1000/256` tokens) and `coding` (`4000/512` tokens) profiles.
   - **Critical check from the `2026-11-16` Session 8 finding (`Q61`):** record **actual mean output tokens completed** alongside `llamacpp:requests_deferred`. In Session 8, `coding` at `C = 32` cut answers short (`68` of `512` tokens on average) while `llamacpp:requests_deferred` stayed `0`, proving request-count and deferred-counter checks alone miss KV-pool truncation.
   - Where the model also fits on the Mac, repeat the same profile against a local Mac server (`127.0.0.1:18080` without SSH) so remote vs. local TTFT and `tok/s` sit side by side.

5. **Optional `R14` timing in the same sitting** ([design 0056](../../docs/design/0056-frontier-program.md) D9): record (a) 4 GiB model file copy via `scp` vs. cold/warm `oxideswarm submit --input` (noting `--blob-store-mb` and `--blob-cache-mb`, which default to `4096 MiB` and `2048 MiB` in `crates/master/src/blob_store.rs` and `crates/worker/src/blob_cache.rs`), (b) `llama-server` time to `/health` with `--load-mode mmap` vs. `--load-mode none`, and (c) first-token latency with and without `--cache-prompt`.

### Part B: Real coding-agent task and mid-answer failure (`Q98`)

1. Point a coding agent on the Mac (such as `aider` or `opencode`; record the exact agent name and version) at `http://127.0.0.1:18080/v1` over the SSH forward.
2. Ask the agent to make one real, test-checked change in a local repository; record the task description, number of LLM requests sent, wall-clock duration, and whether the repository test passed. Repeat once with the model running locally on the Mac if it fits.
3. Start a long streaming answer and **stop `llama-server` (or drop the SSH forward) mid-response**. Record exactly what the coding agent printed, whether it hung or errored cleanly, and whether any manual recovery was required (this tests `design 0061` D4's no-retry tunnel contract).

### Record fields required (`design 0061` D3 + `Q98`)

Append dated results to "Trial records" in [design 0061](../../docs/design/0061-first-application-model-tunnel.md) (and Session 8 of [README.md](README.md) for `R22`) with:

- Date (UTC), model file / quantization, server build version, coding agent name and version.
- Both machines (CPU, RAM, GPU; no hostnames, usernames, or IP addresses) and link type (LAN Ethernet / Wi-Fi / WAN).
- Part A table: `C`, aggregate `tok/s`, per-user `tok/s`, mean TTFT (`ms`), mean ITL (`ms/token`), mean completed output tokens vs. target ceiling, and `llamacpp:requests_deferred`.
- Part B table: local vs. remote task outcome, test pass/fail, request count, mid-answer stop behavior, and every manual step or failure encountered.

## 3. Additional Safety Precautions for `R21` Part 2 (Mesh-LLM)

Complementing the 5-step checklist in [2026-12-03-r21-mesh-llm-part1.md](2026-12-03-r21-mesh-llm-part1.md), verify four additional operational precautions before running Mesh-LLM outside the grid on the owner's two machines:

1. **Disable unattended peer downloads and auto-update checks:** start with `--no-peer-model-downloads` (or equivalent config) and `updates.check = false` so Part 2 never fetches unreviewed model files or binaries from peers or upstream release servers during a measurement run.
2. **Verify release archives before executing:** download the release tarball/zip and its `.sha256` checksum directly from GitHub Releases and compare digests locally instead of piping an installer URL directly into a shell.
3. **Audit listening sockets after startup:** run `lsof -nP -iTCP -sTCP:LISTEN` (macOS) / `netstat -ano` (Windows) after launching `mesh-llm` to verify the HTTP gateway binds strictly to `127.0.0.1:9337` and no unintended management or metrics port listens on `0.0.0.0` / `::`.
4. **Loopback isolation boundary if co-located with an OxideSwarm worker:** because `127.0.0.1:9337` is unauthenticated on localhost, any OxideSwarm worker running on the same host with `--isolation off` or `--isolation fs` (which allows loopback sockets) can reach `127.0.0.1:9337`; use `--isolation fs+net` on workers sharing a host with an unauthenticated local model gateway, or keep Part 2 strictly separate from untrusted tasks.

## 4. Source-Checked `design 0067` Codebase Readiness Audit (`master 688ecfeb`)

Audited directly against `origin/master` `688ecfeb` on `2026-12-04` (`Basis: source`):

| `design 0067` / Phase 18 capability | What already exists on `master` (`688ecfeb`) | Exact gap remaining for `0.6.0` (after `0.5.0` protocol 11, `R21` Part 2, and `APP-1`) |
|---|---|---|
| **D2: Usable GPU memory (`FEAT-9b`, `Q62`)** | **Partial (`#512`, `#514`):** `crates/worker/src/gpu.rs::usable_gpu_memory_mb` computes `Budget - CurrentUsage` (Windows DXGI `IDXGIAdapter3::QueryVideoMemoryInfo` in `crates/worker/src/wgpu_engine.rs:777-808`) and Metal `recommendedMaxWorkingSetSize` (`wgpu_engine.rs:758-762`); `crates/core/src/placement.rs` defines `OPT_UNIFIED_VRAM_TAG` (`opt:unified-vram`) and `listed_usable_vram_mb`; `crates/master/src/registry.rs::WorkerInfo::usable_vram_mb` clamps unified VRAM by live heartbeat `ram_available_mb`; `workers --json` (`crates/cli/src/cli_app/tasks.rs:697-710`) and MCP `workers` (`crates/cli/src/mcp/workers.rs:65`) expose `usable_vram_mb`. | (1) Linux NVML (`nvmlDeviceGetMemoryInfo` free * `0.90`) / AMD `/sys/class/drm` probe in `crates/worker/src/wgpu_engine.rs`. (2) Periodic discrete-GPU `usable_vram_mb` field in `WorkerMessage::Heartbeat` (`crates/core/src/protocol.rs` + `Human*`/`Binary*` mirrors + wire layout update under protocol 11+) so a Windows/Linux discrete GPU whose VRAM drops after a local model server starts updates live without re-registering. |
| **D1: Knee-point admission & priority bands (`LLM-14`, `Q61`)** | `crates/master/src/speed.rs` (`SpeedBook`) and `crates/master/src/metrics.rs` (`GET /metrics` Prometheus exposition) exist; `crates/worker/src/control.rs` and `crates/tray` (`#494`) already provide contributor pause/limits and `--no-gpu-tasks` (`NET-9a`/`NET-9b`, `TRAY-1`/`TRAY-4`). | No worker-local loopback engine `/metrics` scraper (`--serve-metrics`), no `interactive` vs. `batch` token-budgeted admission queue in `crates/master/src/`, and no `active_requests` / `kv_usage_permille` / `prompt+output token pool` heartbeat summary. Must include token-pool budgeting (not request count alone) per Session 8 / `Q61`. |
| **D3 / D4: Authenticated model tunnels (`LLM-9`, `Q63`)** | Per-machine Ed25519 + Noise `IK` (`crates/core/src/noise_auth.rs`), `crates/core/src/transport.rs` tagged iroh streams (`STREAM_CONTROL`, `STREAM_DATA`, `STREAM_CLIENT = 0x03`), and `crates/master/src/member_connections.rs` revocation tracking all exist. | Add `serve:` to `RESERVED_TAG_PREFIXES` (`crates/core/src/placement.rs:74`, currently 13 prefixes), add a dedicated `STREAM_TUNNEL` tag in `crates/core/src/transport.rs` and TCP connection type so model byte streams never share `STREAM_CLIENT`/`STREAM_CONTROL`, add `worker --serve <NAME>=127.0.0.1:<PORT>` (refusing non-loopback targets), and add `oxideswarm llm connect --service <NAME>`. Direct peer fast-rail tickets (`Q63`) wait until single-hop `LLM-9` works. |
| **Contributor / gamer coexistence** | `NET-9a`/`NET-9b` (`#478`, `#481`) and `TRAY-1`/`TRAY-4` (`#494`) ship `--no-gpu-tasks` and Windows full-screen pause in `0.4.7`/`0.4.9`. | When `LLM-2` / `LLM-9` land, ensure `oxideswarm worker pause` and `TRAY-4` full-screen pause cleanly stop admitting new model requests (and drain or mark `REMOTE_PAUSED` for `LLM-14`) without breaking existing `TaskResult` hand-back. |

## 5. Recommended Next Owner Actions (Zero Code Built Here)

1. Run **Section 2** (`APP-1` + two-machine `R22`) in one sitting between the Mac and RTX 5060 Ti desktop and append the dated tables to [design 0061](../../docs/design/0061-first-application-model-tunnel.md) and Session 8 of [README.md](README.md).
2. Run **`R21` Part 2** on the same two machines using [2026-12-03-r21-mesh-llm-part1.md](2026-12-03-r21-mesh-llm-part1.md) plus **Section 3**, then record the `Q54` close/narrow calls for `LLM-1`, `LLM-6`, `LLM-12`, and `LLM-13`.
3. Keep all `0.6.0` Phase 18 implementation work gated behind `0.5.0` (protocol 11, `Q101`) and those two owner records.
