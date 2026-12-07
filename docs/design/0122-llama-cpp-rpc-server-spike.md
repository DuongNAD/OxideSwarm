# 0122: llama.cpp ggml-rpc-server spike on RTX 5060 Ti and Apple M5

Status: Draft (Design only; empirical spike record; builds nothing; no new BACKLOG items)
Created: 2026-12-07    Updated: 2026-12-07

## Summary

Documents the live multi-machine spike running upstream `llama.cpp` `ggml-rpc-server` as an ordinary OxideSwarm `0.4.8` grid task on a Windows 11 NVIDIA RTX 5060 Ti worker driven from a macOS Apple M5 client over home LAN TCP.
Across 6 measured `llama-bench` runs (2 models, zero downloads, zero custom OxideSwarm inference code), remote single-GPU RPC offload (`RPC0`) delivered `3.02x` higher `pp512` prompt throughput than Apple M5 local Metal (`5,953.54` vs `1,970.16 tok/s` on `qwen2.5-1.5b`) and `1.09x` on `gemma-4-E4B` (`1,241.96` vs `1,137.07 tok/s`), while `50/50` cross-LAN layer splitting (`MTL0/RPC0`) degraded both prefill and decode.
These measurements confirm [design 0067](0067-multi-node-llm-serving-and-admission.md) and [design 0062](0062-model-weights-into-remote-memory.md) and specify how existing `0.6.0` items (`LLM-4`, `LLM-9`, `LLM-12`, `HOST-3`, `HOST-4`, `TOOL-2`, `FEAT-9b`, `AX-3`) fit together without adding a custom OxideSwarm inference engine or new backlog items.

## Context

- **What OxideSwarm `0.4.8` already provides (checked on `master` `7310e90c`):**
  - GPU discovery and usable-VRAM scheduling tags (`FEAT-9b`, `opt:usable-vram-mb`, `crates/worker/src/gpu.rs`, `crates/master/src/scheduler.rs`).
  - OS- and GPU-targeted task submission (`oxideswarm submit --os windows --gpu --timeout-secs <N> -- <CMD>`, `crates/cli/src/cli_app.rs`).
  - Process-tree containment and clean cancellation (`crates/worker/src/process_tree.rs` Windows Job Object / Unix process group, `oxideswarm cancel <TASK_ID>`).
  - AEAD-encrypted cluster transport (`crates/core/src/noise_auth.rs`, `crates/core/src/transport.rs`) and content-addressed blob transfer (`crates/master/src/blob_store.rs`, `crates/core/src/blob_transfer.rs`).
- **Prior model-track design records:**
  - [Design 0038](0038-large-language-model-inference.md) establishes physical network limits on consumer LANs and rules out intra-layer tensor parallelism over commodity Ethernet or Wi-Fi.
  - [Design 0061](0061-first-application-model-tunnel.md) defines the authenticated client-to-worker loopback tunnel (`LLM-9`) so model servers never bind raw unauthenticated TCP ports on LAN interfaces.
  - [Design 0062](0062-model-weights-into-remote-memory.md) defines streaming model weights directly into remote worker memory (`LLM-12`, `LLM-13`) and running the head process for split models (`R15`–`R18`, `LLM-4`).
  - [Design 0067](0067-multi-node-llm-serving-and-admission.md) analyzes concurrency knee-points and predicts that single-worker placement beats cross-LAN layer splitting whenever a model fits inside one worker's usable VRAM.
  - [Design 0114](0114-llm-worker-host.md) keeps upstream engines (`Q105`) and plans host tuning (`HOST-1`–`HOST-5`) rather than a custom engine or OS.
- **Question answered by this spike:**
  Can `oxideswarm 0.4.8` schedule, isolate, expose, and tear down upstream `llama.cpp` `ggml-rpc-server` on an NVIDIA RTX 5060 Ti worker during an active cluster workload, and what are the real loopback, single-GPU LAN offload, and `50/50` split throughput numbers against an Apple M5 client?

## Goals

- **G1.** Verify that upstream `ggml-rpc-server` runs unmodified as an OxideSwarm `0.4.8` grid task with clean Job Object teardown (`0` orphaned processes).
- **G2.** Measure direct local baselines (`CUDA0`, `MTL0`), Windows grid-task loopback RPC (`RPC0`), cross-machine Mac -> RTX 5060 Ti LAN RPC (`RPC0`), and `50/50` hybrid split (`MTL0/RPC0`) on two GGUF models already present on disk (`0` downloads, `0` firewall/OS changes).
- **G3.** Record empirical placement guidance and exact operational gaps for existing `0.6.0` items (`LLM-4`, `LLM-9`, `LLM-12`, `HOST-3`, `HOST-4`, `TOOL-2`, `AX-3`).
- **G4.** Add zero product code and zero new `docs/BACKLOG.md` items.

## Non-goals

- Implementing an inference engine, GGUF parser, or custom RPC protocol inside OxideSwarm (`Q105`, [design 0114](0114-llm-worker-host.md)).
- Exposing unauthenticated `ggml-rpc-server` TCP ports in production (the spike used an explicit temporary home-LAN lab cluster only; production serving requires `LLM-9` loopback tunneling).
- Adding new wire protocol frames, CLI flags, or `docs/BACKLOG.md` items.

## Design

### D1. Measured spike environment and benchmark results

#### Hardware and software

| Role | Platform | Compute device | Pre-existing `llama.cpp` build (`0` downloads) |
| :--- | :--- | :--- | :--- |
| GPU worker + Master | Windows 11 Pro `x86_64`, 20 logical CPUs, 48 GiB RAM | NVIDIA GeForce RTX 5060 Ti (`16,283 MiB` total VRAM, `15,172 MiB` free, CUDA CC `12.0`) | `1.1.0-dev` build `12810` (`ca123ba76`, CUDA 13.5, `ggml-rpc-server`, `RPC server v10.0.2`) |
| Client | macOS `arm64`, 10-core Apple M5, 32 GiB unified memory | Apple M5 Metal (`MTL0`) | Build `12845` (`b80ec40d`, built with `-DGGML_RPC=ON -DGGML_METAL=ON`, `RPC_PROTO v10.0`) |
| Cluster and network | Home LAN direct TCP (`5.4 ms` TCP connect RTT) | `oxideswarm 0.4.8` (`release/0.4.8-q108` `93664f53`, `--release --features gpu-wgpu`) | Concurrent with a 3-machine overnight soak cluster |

#### Commands executed

On the Windows 11 master/GPU host (loopback check):

```powershell
oxideswarm submit --os windows --gpu --timeout-secs 180 -- <GGML_RPC_SERVER> -H 127.0.0.1 -p <RPC_PORT_LOCAL> -d CUDA0 -c
```

On the Windows 11 master/GPU host (cross-machine LAN lab check):

```powershell
oxideswarm submit --os windows --gpu --timeout-secs 600 -- <GGML_RPC_SERVER> -H <GPU_WORKER_IP> -p <RPC_PORT> -d CUDA0 -c
```

On the macOS Apple M5 client (device discovery and throughput measurements):

```bash
llama-bench --rpc <GPU_WORKER_IP>:<RPC_PORT> --list-devices
llama-bench -m <MODEL_GGUF> -p 512 -n 128 -r 3 -ngl 99 --rpc <GPU_WORKER_IP>:<RPC_PORT> -dev RPC0
llama-bench -m <MODEL_GGUF> -p 512 -n 128 -r 3 -ngl 99 --rpc <GPU_WORKER_IP>:<RPC_PORT> -dev MTL0,RPC0 -ts 1,1
```

On the Windows 11 master/GPU host (teardown):

```powershell
oxideswarm cancel <TASK_ID>
```

#### Grid task lifecycle

| Run (2026-12-06 UTC) | Target bind | Startup to TCP listen | Teardown via `oxideswarm cancel` |
| :--- | :--- | :--- | :--- |
| Loopback RPC check (`16:13Z`) | `127.0.0.1:<RPC_PORT_LOCAL>` | `0.86 s` | Closed `< 2 s`, `0` orphaned processes |
| Cross-machine LAN spike (`16:17Z`–`16:22Z`) | `<GPU_WORKER_IP>:<RPC_PORT>` | `10.42 s` (queued behind active soak tasks) | Closed `< 2 s`, `0` orphaned processes |

`llama-bench --rpc <GPU_WORKER_IP>:<RPC_PORT> --list-devices` on the Apple M5 client immediately enumerated `RPC0: <GPU_WORKER_IP>:<RPC_PORT> (16283 MiB, 15172 MiB free)`.

#### Measured throughput (`llama-bench -p 512 -n 128 -r 3 -ngl 99`)

Model 1: `qwen2.5-1.5b-instruct-q4_k_m.gguf` (`1.04 GiB`, `1.78 B` parameters):

| Execution path | Client host | Device(s) | Flash attention (`-fa`) | `pp512` (`tok/s`) | `tg128` (`tok/s`) | `pp512` vs Mac M5 | Wall time |
| :--- | :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| Windows RTX 5060 Ti direct (local baseline) | Windows | `CUDA0` | `1` | `15,604.69 ± 771.97` | `299.26 ± 0.93` | `7.92x` | — |
| Windows grid-task RPC loopback | Windows | `RPC0` (loopback) | `1` | `15,570.51 ± 666.05` | `232.00 ± 30.10` | `7.90x` | — |
| Mac M5 Metal direct (local baseline) | macOS | `MTL0` | default | `1,970.16 ± 35.03` | `73.79 ± 0.52` | `1.00x` | — |
| Mac -> RTX 5060 Ti grid-task RPC | macOS | `RPC0` (LAN) | default | `5,953.54 ± 370.23` | `63.33 ± 1.32` | `3.02x` | `15.77 s` |
| Mac M5 + RTX 5060 Ti `50/50` split | macOS | `MTL0/RPC0` (LAN) | default | `2,692.43 ± 98.77` | `38.60 ± 3.46` | `1.37x` | `15.84 s` |

Model 2: `gemma-4-E4B-it-qat-UD-Q4_K_XL.gguf` (`3.91 GiB`, `7.46 B` parameters):

| Execution path | Client host | Device(s) | Flash attention (`-fa`) | `pp512` (`tok/s`) | `tg128` (`tok/s`) | `pp512` vs Mac M5 | Wall time |
| :--- | :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| Windows RTX 5060 Ti direct (local baseline) | Windows | `CUDA0` | `1` | `8,750.99 ± 305.49` | `119.64 ± 0.61` | `7.70x` | — |
| Windows grid-task RPC loopback | Windows | `RPC0` (loopback) | `1` | `5,719.23 ± 1,304.32` | `99.28 ± 0.18` | `5.03x` | — |
| Mac M5 Metal direct (local baseline) | macOS | `MTL0` | default | `1,137.07 ± 7.14` | `29.32 ± 0.34` | `1.00x` | — |
| Mac -> RTX 5060 Ti grid-task RPC | macOS | `RPC0` (LAN) | default | `1,241.96 ± 55.78` | `20.62 ± 7.64` | `1.09x` | `33.10 s` |
| Mac M5 + RTX 5060 Ti `50/50` split | macOS | `MTL0/RPC0` (LAN) | default | `86.71 ± 2.69` | `21.55 ± 0.45` | `0.08x` | `54.69 s` |

### D2. Empirical placement policy for `0.6.0`

1. **Single-GPU whole-model serving (`llama-server` over `LLM-9`) wins whenever the model fits in one worker's usable VRAM (`opt:usable-vram-mb`, `FEAT-9b`).**
   - On loopback, `ggml-rpc-server` reaches `99.8%` (`pp512`) and `77.5%` (`tg128`) of direct CUDA on `qwen2.5-1.5b`, and `65.4%` (`pp512`) and `83.0%` (`tg128`) on `gemma-4-E4B`.
   - Over LAN TCP (`5.4 ms` RTT), `RPC0` still beats Apple M5 local Metal on prefill (`3.02x` on `qwen2.5-1.5b`, `1.09x` on `gemma-4-E4B`), but per-token decode (`tg128`) pays RPC synchronization latency (`63.33` vs `299.26 tok/s` local CUDA; `20.62` vs `119.64 tok/s` local CUDA).
   - Running `llama-server` directly on the GPU worker behind an `LLM-9` loopback HTTP tunnel avoids per-token RPC round-trips while keeping the full local CUDA decode rate.
2. **Cross-LAN `ggml-rpc-server` splitting (`MTL0/RPC0`) is strictly a memory-overflow mechanism, never a speed-up for models that fit on one GPU.**
   - Splitting `qwen2.5-1.5b` `50/50` cut `pp512` from `5,953.54` to `2,692.43 tok/s` and `tg128` from `63.33` to `38.60 tok/s`.
   - Splitting `gemma-4-E4B` `50/50` collapsed `pp512` from `1,241.96` to `86.71 tok/s` (`0.08x` Mac M5 local) and raised benchmark wall time from `33.10 s` to `54.69 s`.
   - Use multi-worker `ggml-rpc-server` pooling (`LLM-4`, [design 0062](0062-model-weights-into-remote-memory.md)) only when total model weights + KV cache exceed any single worker's usable VRAM/RAM (for example pooling `16 GiB` RTX VRAM + `32 GiB` Apple M5 unified memory for `32 B`–`70 B` Q4 models without writing weight files to worker disk).

### D3. Operational gaps mapped to existing `0.6.0` items

| Gap observed in spike | Existing planned item | Concrete requirement informed by this spike |
| :--- | :--- | :--- |
| `ggml-rpc-server` speaks raw unauthenticated TCP | `LLM-9` ([design 0061](0061-first-application-model-tunnel.md)), `LLM-4` ([design 0062](0062-model-weights-into-remote-memory.md)) | Bind `ggml-rpc-server` strictly to `127.0.0.1:<PORT>` inside the worker and forward RPC bytes exclusively over OxideSwarm's authenticated AEAD tunnel (`crates/core/src/noise_auth.rs`). |
| Client and server must speak compatible `ggml-rpc` protocol versions (`RPC_PROTO v10.0` paired with `RPC server v10.0.2`) | `TOOL-2` ([design 0110](0110-tools-on-kit-machines.md)) | Distribute `llama.cpp` binaries as version-pinned content-addressed tool packs so head and RPC workers always match protocol versions. |
| Caller had to choose a static port and poll TCP for readiness | `AX-3` (`PR #516`), `LLM-9` | Stream startup stdout/stderr or emit a structured ready-port event once `Starting RPC server` binds, using ephemeral loopback port `0` where supported. |
| Standard grid tasks require bounded `--timeout-secs` and run at `BelowNormal` priority (`crates/worker/src/process_tree.rs`) | `HOST-3` ([design 0114](0114-llm-worker-host.md)), `LLM-9` | Dedicated model-service tasks need a renewable service lease and normal/pinned process profile (`HOST-3`) instead of batch-task timeouts and `BelowNormal` priority. |

## Compatibility

- No wire format change, no config key change, and no CLI change.
- Spike executed cleanly on unmodified `oxideswarm 0.4.8` (`protocol 10`, store format `4`) with `0` regressions to concurrent batch tasks.
- Future tunneling (`LLM-4`, `LLM-9`) and live output (`AX-3`) belong to `protocol 11` and `0.6.0` per [design 0061](0061-first-application-model-tunnel.md) and [design 0062](0062-model-weights-into-remote-memory.md).

## Security

- **Raw RPC exposure warning:** Upstream `ggml-rpc-server` performs no authentication, authorization, or transport encryption. It must never be bound to `0.0.0.0` or exposed on untrusted or public networks.
- **Production posture (Planned in `LLM-4`/`LLM-9`):** Bind `ggml-rpc-server` only to `127.0.0.1` and carry client traffic through OxideSwarm's Noise/AEAD authenticated tunnel, preserving per-member ACLs and revocation (`ENROLL-1`).
- **Process cleanup:** Verified during the spike that Windows Job Object containment (`crates/worker/src/process_tree.rs`) terminates `ggml-rpc-server` and closes its socket within `< 2 s` on `oxideswarm cancel`, leaving zero orphaned listeners.
- **No secrets or private topology:** This record redacts all local IPs, ports, binary paths, and cluster secrets.

## Test plan

- **Spike measurements (Completed 2026-12-06):** `6/6` `llama-bench -p 512 -n 128 -r 3 -ngl 99` runs recorded above (`2` loopback RPC runs on Windows RTX 5060 Ti + `4` cross-machine Mac M5 -> RTX 5060 Ti LAN runs), `0` failed tasks, `0` orphaned processes, `0` downloads, `0` firewall/system changes.
- **Documentation hygiene (Completed 2026-12-07):** `python tests/test_m1_challenger_hygiene.py` (`5/5 PASS`, `0` broken links or anchors, `0` CRLF).
- **Future implementation gates (Planned for `0.6.0`):** loopback-only bind enforcement tests and AEAD tunnel integration tests under `LLM-4` and `LLM-9`; multi-node `> 16 GiB` model overflow benchmark when `32 B`+ weights are evaluated.

## Work items

No new `docs/BACKLOG.md` items are created by this spike record. Findings feed directly into the existing planned `0.6.0` items below:

| ID | Item | Files | Done when | Status |
| :--- | :--- | :--- | :--- | :--- |
| `FEAT-9b` | Usable-VRAM discovery and scheduling (`opt:usable-vram-mb`) | `crates/worker/src/gpu.rs`, `crates/master/src/scheduler.rs` | Single-GPU placement knows free VRAM before choosing whole-model vs split serving | Implemented |
| `LLM-9` | Authenticated loopback tunnel from client to worker model server ([design 0061](0061-first-application-model-tunnel.md)) | `crates/core/`, `crates/master/`, `crates/worker/`, `crates/cli/` | `llama-server` and `ggml-rpc-server` bind `127.0.0.1` only and serve authorized members over OxideSwarm AEAD streams | Planned |
| `LLM-4` | Tunneled `ggml-rpc-server` pool for models exceeding single-GPU VRAM ([design 0062](0062-model-weights-into-remote-memory.md)) | `crates/worker/`, `crates/cli/`, `docs/guides/` | Multi-worker RPC pooling activates only when model footprint exceeds one worker's usable VRAM | Planned |
| `LLM-12` | Streamed model weights into remote worker memory without disk copy ([design 0062](0062-model-weights-into-remote-memory.md)) | `crates/worker/`, `crates/cli/` | Worker loads streamed tensors into memory for single-GPU serving without retaining GGUF files on disk | Planned |
| `TOOL-2` | Version-pinned portable tool packs (`llama.cpp` client/server parity, [design 0110](0110-tools-on-kit-machines.md)) | `crates/worker/`, `crates/cli/` | Head and RPC workers automatically run matching `ggml-rpc` protocol versions | Planned |
| `HOST-3` | Tuned process profile for dedicated model-service tasks ([design 0114](0114-llm-worker-host.md)) | `crates/worker/src/process_tree.rs`, `crates/worker/src/client.rs` | Model-service tasks opt out of `BelowNormal` priority and fixed batch timeouts | Planned |

## Status log

- 2026-12-06: Executed live 2-machine RTX 5060 Ti + Apple M5 `ggml-rpc-server` spike on `oxideswarm 0.4.8` (`release/0.4.8-q108` `93664f53`, `6/6` benchmark runs, `0` downloads, `0` firewall changes); raw numbers recorded in hub `test_runs/llm_rpc_spike_2026-12-07.md`.
- 2026-12-07: Claimed `design 0122` (`claims/design/0122__win__20261207T053805789238Z__da8f0c29.json`) and authored this design-only spike record (`agent-win/docs-batch-2026-12-07`, no product code, no new `docs/BACKLOG.md` items).
