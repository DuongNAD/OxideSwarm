# `APP-1` + Two-Machine `R22` Trial Record (2026-12-05, Authenticated OxideSwarm P2P)

Dated trial record for `APP-1` ([design 0061](../../docs/design/0061-first-application-model-tunnel.md) D3/`Q98`, D4) and two-machine `R22` ([design 0067](../../docs/design/0067-multi-node-llm-serving-and-admission.md) D1/D5/`Q60`/`Q61`), following the operator protocol in [2026-12-04-phase6-app1-and-0067-readiness.md](2026-12-04-phase6-app1-and-0067-readiness.md). Zero new product code was built; no hostnames, usernames, LAN IP addresses, credentials, or local file paths are recorded.

## 1. Environment & Setup

- **Date (UTC):** `2026-12-05` (`06:39–07:05 UTC`)
- **Repository commit:** `origin/master` `951fb4b5` / `0eba56ea` (`v0.4.7`, Protocol 10)
- **Model (existing local weights on both machines, no downloads):** `gemma-4-E4B-it-qat-UD-Q4_K_XL.gguf` (`4,020 MiB`)
- **Client machine (and local comparison):** macOS `aarch64`, Apple M5 (10-core CPU, Apple M5 Metal GPU, 32 GiB unified RAM, AC power); local server `llama-server` build `9430` (`Metal`, `-ngl 99 --ctx-size 65536 --parallel 4 --metrics`, bound strictly to `127.0.0.1`, loaded in `2.46–4.32 s`)
- **Remote GPU server machine:** Windows 11 Pro `x86_64`, 20-core CPU, 48 GiB RAM, NVIDIA GeForce RTX 5060 Ti (16 GiB VRAM, `usable_vram_mb = 15,083 MiB` via DXGI, AC power); `llama-server` build `10840` (`CUDA0`, `-ngl 99 --ctx-size 65536 --parallel 4 --metrics`, bound strictly to `127.0.0.1:18080` inside a grid task; loaded in `3.10 s`, `6,835 MiB` VRAM used / `9,216 MiB` free alongside a co-resident 24 h endurance soak)
- **Coding agent (Part B):** `OpenAI Codex v0.144.1` (`codex-cli 0.144.1`, `wire_api = "responses"`, `/v1/responses`)
- **Transport:** Isolated authenticated OxideSwarm `--p2p` master over iroh relay (cluster-secret AEAD auth, zero `--insecure`, zero `0.0.0.0` listeners, zero SSH). Because `LLM-9` (`oxideswarm llm connect`) is not yet built, Mac client requests reached the RTX worker's loopback server via authenticated `oxideswarm submit --require-tag app1 --wait` grid tasks (and a scratch loopback-only HTTP shim on the Mac for `codex exec`).

### Context-pool preflight finding

With `--ctx-size 16384 --parallel 4`, `llama-server` allocates `4,096` tokens per slot (`16,384 / 4`). Both the `R22` `coding` profile (`~3,700+` input tokens + `512` output) and `OpenAI Codex v0.144.1` (`9,026`-token initial system+tools prompt on `/v1/responses`) failed immediately with HTTP `400 exceed_context_size_error (n_ctx: 4096)`. Raising the shared pool to `--ctx-size 65536 --parallel 4` (`16,384` tokens/slot) fit comfortably in RTX 5060 Ti VRAM (`6,835 / 16,311 MiB`) and Apple M5 unified memory with zero context errors or output truncations.

## 2. Part A: Two-Machine `R22` Sweep & End-to-End P2P Latency

### A1. Same-model `R22` concurrency sweep (`chat` ~1,000/256 and `coding` ~3,700/512)

The RTX 5060 Ti sweep ran from a benchmark script submitted from the Mac over authenticated P2P (`200.4 s` worker execution / `201.7 s` Mac wall-clock, `0` errors); the Apple M5 local sweep ran the identical script directly against `127.0.0.1`.

**`chat` (~1,000 input / 256 max output tokens):**

| C | Mac M5 Agg tok/s | Mac M5 User tok/s | Mac M5 TTFT mean/p95 (ms) | Mac M5 ITL (ms) | RTX 5060 Ti Agg tok/s | RTX 5060 Ti User tok/s | RTX 5060 Ti TTFT mean/p95 (ms) | RTX 5060 Ti ITL (ms) | Mean Out / Ceiling (Mac / RTX) | `requests_deferred` (Mac / RTX) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 29.02 | 29.08 | 212.4 / 253.2 | 33.73 | **100.26** | **100.29** | **70.9 / 77.3** | **9.72** | 248.0 / 246.0 (256) | 0 / 0 |
| 2 | 38.65 | 19.90 | 380.1 / 481.3 | 49.54 | **171.45** | **89.09** | **121.2 / 139.7** | **10.78** | 242.5 / 245.8 (256) | 0 / 0 |
| 4 | 55.64 | 14.39 | 579.5 / 659.2 | 67.55 | **268.04** | **70.11** | **201.2 / 227.1** | **13.50** | 245.0 / 244.5 (256) | 0 / 0 |
| 8 | 63.45 | 10.23 | 11,926.2 / 16,622.8 | 60.73 | **265.72** | **43.37** | **2,890.1 / 3,913.1** | **13.80** | 252.1 / 251.7 (256) | 4 / 4 |

**`coding` (~3,700 input / 512 max output tokens):**

| C | Mac M5 Agg tok/s | Mac M5 User tok/s | Mac M5 TTFT mean/p95 (ms) | Mac M5 ITL (ms) | RTX 5060 Ti Agg tok/s | RTX 5060 Ti User tok/s | RTX 5060 Ti TTFT mean/p95 (ms) | RTX 5060 Ti ITL (ms) | Mean Out / Ceiling (Mac / RTX) | `requests_deferred` (Mac / RTX) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 29.53 | 29.53 | 218.1 / 221.1 | 33.51 | **95.40** | **95.43** | **172.2 / 184.7** | **10.17** | 512.0 / 512.0 (512) | 0 / 0 |
| 2 | 43.56 | 21.78 | 389.8 / 390.4 | 45.24 | 66.41* | 33.21* | 332.8 / 334.8 | 29.52* | 512.0 / 512.0 (512) | 0 / 0 |
| 4 | 60.25 | 15.08 | 651.1 / 728.2 | 65.18 | **263.71** | **65.94** | **630.3 / 643.4** | **13.96** | 512.0 / 512.0 (512) | 0 / 0 |
| 8 | 60.84 | 11.54 | 17,202.6 / 33,731.1 | 64.54 | **261.79** | **41.08** | **6,534.0 / 8,614.5** | **14.00** | 512.0 / 512.0 (512) | 4 / 4 |

*\*RTX `coding C=2` briefly overlapped a co-resident 24 h endurance soak burst on the GPU host.*

- **Speedup:** RTX 5060 Ti outperformed Apple M5 Metal by **3.23×–3.45×** at `C=1` and **4.38×–4.82×** at `C=4`, keeping ITL well below the `25 ms` interactive target (`9.7–14.0 ms` vs. `33.5–67.6 ms` on Apple M5).
- **Admission knee:** With `--parallel 4`, throughput plateaued at `C=4` on both machines while `C=8` triggered `requests_deferred = 4` and a **10×–26×** TTFT jump (`201 -> 2,890 ms` RTX `chat`; `630 -> 6,534 ms` RTX `coding`; `651 -> 17,203 ms` Mac `coding`). Zero early KV truncations occurred (`512/512` across all `coding` levels).

### A2. End-to-end Mac client → P2P grid task → RTX 5060 Ti → Mac client latency

Submitting 4 streaming chat requests (`max_tokens=128`, `68–83` actual output tokens) via one-shot `oxideswarm submit --require-tag app1 --wait`:

| Mode | Completed | Burst Wall (ms) | Mac E2E Mean / Range (ms) | Worker Inference Mean / Range (ms) | Cold P2P Submit Overhead Mean / Range (ms) |
|---|---:|---:|---:|---:|---:|
| Sequential (`C=1`) | 4/4 | — | 2,870 (2,764–2,998) | 887 (760–1,027) | **1,983** (1,737–2,102) |
| Concurrent (`C=4`) | 4/4 | 2,938 | 2,878 (2,819–2,929) | 1,020 (885–1,118) | **1,858** (1,722–1,934) |

Each one-shot CLI `submit` paid `~1.86–1.98 s` of cold iroh P2P relay handshake + process spawn + full-reply buffering (no incremental streaming back to the Mac), quantifying the exact latency penalty `LLM-9` persistent tunnels remove.

## 3. Part B: Coding Agent Task (`OpenAI Codex v0.144.1`) & Mid-Answer Stop

Task: Fix two intentional bugs in a scratch Python module (`TokenBudgetQueue`) verified by 3 `unittest` tests, without editing the test file.

| Run | Model Location | Requests (`HTTP 200`) | Wall Time (s) | Mean Turn (s) | Mean Worker (ms) | Mean P2P Overhead (ms) | Unit Test Result (`3` tests) |
|---|---|---:|---:|---:|---:|---:|---|
| Local | Mac Apple M5 (`llama-server 9430`) | 12/12 | 233.46 | 19.46 | 19,114 | 0 | FAIL (4B model derived both fixes logically; shell `cat <<EOF` escaped `\"\"\"` -> `SyntaxError`) |
| Remote P2P (Run 1) | RTX 5060 Ti (`llama-server 10840`) via P2P grid | 9/9 | **68.83** | **7.65** | 4,618 | 1,355 | FAIL (4B model applied both fixes but dropped `if priority == "batch":` -> `ValueError`) |
| Remote P2P (Follow-up) | RTX 5060 Ti (`llama-server 10840`) via P2P grid | 10/10 | **76.23** | **7.62** | 6,058 | 1,235 | FAIL (4B model failed to restore the dropped line cleanly) |

- **Remote vs. local:** Even over cold per-turn P2P grid tasks (`~1.24–1.36 s` overhead/turn), remote RTX 5060 Ti completed agent turns **2.55× faster** than Apple M5 local (`7.6 s/turn` vs. `19.5 s/turn`) with `19/19` HTTP `200` responses and zero transport drops. Both runs showed that a `4B` Q4 model can drive multi-turn `/v1/responses` shell tools but struggles with multi-line file edits, motivating offloading larger models onto desktop GPUs.
- **Mid-answer stop (`oxideswarm cancel` on the server task):** Running `oxideswarm cancel` from the Mac while a long generation prompt was in flight completed in `3.05 s` (`rc=0`), forcibly resetting the in-flight request mid-answer (`WinError 10054 ConnectionResetError` at `3,127 ms` worker time) and closing `127.0.0.1:18080` cleanly (all subsequent probes hit `WinError 10061 ConnectionRefusedError`). Server-side verification confirmed `0` orphan `llama-server.exe` processes and immediate RTX 5060 Ti VRAM reclamation (`6,835 -> 2,966 MiB` used immediately on cancel; `2,799 MiB` post-teardown). On receiving HTTP `502`, `OpenAI Codex v0.144.1` printed `ERROR: Reconnecting... 1/5` and entered a client-side retry loop lasting `> 33 s` until stopped by a `30 s` watchdog — confirming [design 0061](../../docs/design/0061-first-application-model-tunnel.md) D4's rule that `LLM-9` must never add its own silent retry layer and should close the local listener promptly when the remote service stops.
