# Spike R21 Part 1: Reading Mesh-LLM and Skippy (2026-12-03)

Part 1 of spike `R21` ([design 0064](../../docs/design/0064-research-of-2026-11-13-and-route.md) D3, `Q54`, [design 0067](../../docs/design/0067-multi-node-llm-serving-and-admission.md) context). This is a primary-source document and source-code reading only — no software was installed, no code was added to OxideSwarm, and no third-party performance figures are repeated. **Part 2** (installing Mesh-LLM outside the grid on two machines after reviewing access control and serving one model) stays with the owner.

## Audited Repositories, Versions, and Licences

Read directly from upstream GitHub repositories on `2026-12-03`:

| Repository | Latest Release Tag | Workspace / Pin Version | Audited `main` Commit | Licence | Role |
|---|---|---|---|---|---|
| `https://github.com/Mesh-LLM/mesh-llm` | `v0.80.0` (`2026-11-16`) | `Cargo.toml` `0.81.0-rc.1` | `b5b4102fb2c5bf6aead53ab0aa8060f0d5374e21` (`2026-12-03`) | `LICENSE`: `Apache-2.0` (`Cargo.toml`: `MIT OR Apache-2.0`) | Peer discovery, admission, encrypted iroh QUIC transport, HTTP routing proxy, plugins, console, SDKs |
| `https://github.com/Mesh-LLM/skippy` | `v0.80.8` (`2026-12-01`) | Pinned `=0.80.8` in Mesh-LLM `Cargo.toml` | `cca9ae35f51a3731b061576e33c2d66d3d877e92` (`2026-12-03`) | `LICENSE`: `Apache-2.0` | Inference engine built on patched `llama.cpp` (loaded dynamically via `skippy-api::native_runtime`), model acquisition, explicit stage splits, OpenAI/Anthropic/SystemOne HTTP frontend |

`Mesh-LLM/mesh-llm` does **not** statically link `llama.cpp`: its root `Cargo.toml` enables `skippy-api` with `features = ["dynamic-native-runtime"]` and loads a packaged Skippy native runtime bundle at run time (`README.md`, `Cargo.toml`).

## Answers to the Six Questions of Design 0064 D3

### 1. How a model reaches a node

- **Direct HuggingFace / catalog download or local file:** `mesh-llm serve --model <name-or-hf-ref>` or `--gguf /path/to/model.gguf` downloads or opens GGUF files via `skippy-hf-hub` / `skippy-model-hf::store`, caching them under `SKIPPY_DATA_DIR`, `HF_HUB_CACHE`, `HUGGINGFACE_HUB_CACHE`, `HF_HOME`, `HF_XET_CACHE`, or `XDG_CACHE_HOME` (`Mesh-LLM/skippy`: `docs/ARCHITECTURE.md`, `crates/skippy-commands/src/models/download.rs`; `Mesh-LLM/mesh-llm`: `README.md`, `mesh/crates/mesh-llm-host-runtime/src/models/catalog.rs`).
- **Stage layer-package repositories for splits:** For split models (`--split` with `hf://meshllm/<repo>@<rev>`), Skippy introduces immutable **layer-package repositories** (`skippy models package` and `skippy models certify`, `Mesh-LLM/skippy`: `docs/LAYER_PACKAGE_REPOS.md`). Consumers pin a repository revision, and certification verifies the manifest, file roster, content hashes, layer coverage, native ABI, recipe, and model identity before executing a stage.
- **No peer-to-peer memory-only weight push:** Mesh-LLM does not stream raw GGUF tensors directly from one machine's disk into another worker's RAM without storing artifacts on the worker's disk (the model of OxideSwarm's `LLM-12` / `LLM-13` and [design 0062](../../docs/design/0062-model-weights-into-remote-memory.md)).

### 2. Whether a node needs the file

- **Serving / compute worker nodes: yes.** A solo host needs the full local GGUF on disk (`mmap = true` by default in `Mesh-LLM/skippy`: `docs/SERVING_SETTINGS.md`). A split worker needs either the exact verified model bytes referenced by its `stage-N.json` plan (`Mesh-LLM/skippy`: `docs/SKIPPY_SPLITS.md`) or the certified stage layer-package files for its assigned layer range (`docs/LAYER_PACKAGE_REPOS.md`).
- **API-only client nodes: no.** A node started with `mesh-llm client --join <token>` (`NodeRole::Client`, `mesh/docs/design/DESIGN.md`) holds zero model files locally and exposes `127.0.0.1:9337/v1`, tunneling requests over encrypted iroh QUIC to remote hosts.

### 3. How a request is routed

- Every node runs a local HTTP proxy at `127.0.0.1:9337` exposing OpenAI-compatible (`/v1/chat/completions`, `/v1/models`), Anthropic Messages, and `/systemone` routes (`Mesh-LLM/skippy`: `docs/ARCHITECTURE.md`; `Mesh-LLM/mesh-llm`: `README.md`, `mesh/crates/mesh-llm-host-runtime/src/network/proxy.rs`).
- `network/proxy.rs` peeks at the `model` field in POST bodies and routes via a priority order (`README.md`, `mesh/docs/design/DESIGN.md`):
  1. **Local solo execution** when local VRAM fits (`VRAM >= model_size * 1.1`, one model per node to avoid VRAM double-commitment).
  2. **Peer HTTP tunnel** (`QUIC` stream type `0x04` `TUNNEL_HTTP`) to a peer hosting the requested model, guided by gossiped `PeerAnnouncement` admission state (`ACCEPTING`, `ACCEPTING_DEPRIORITIZED`, `REMOTE_PAUSED`, `ALL_PAUSED`), cache-affinity evidence (`network/affinity.rs`), and local-only `routing_affinity.target_reputation` (`mesh/docs/MESHES.md`).
  3. **Skippy stage split** when the model exceeds any single node (`inference/election.rs`).
- **HTTP/1.1 connection contract caveat:** For routed requests, the proxy buffers one full request per TCP connection, rewrites upstream to `Connection: close`, and drops any further pipelined/keep-alive bytes on that connection (`mesh/docs/design/DESIGN.md`). Callers must not assume per-request routing over persistent HTTP/1.1 keep-alive connections.
- **Built-in Laya decision model:** Small nodes (`1`–`8 GB` fit capacity) default to `meshllm/laya-multilingual-F16-GGUF`, serving typed `/systemone` decisions rather than chat completions (`mesh/docs/MESHES.md`).
- **No request-priority tiers yet:** Mesh-LLM's root `Cargo.toml` explicitly notes: `Pinned to Skippy release v0.80.8. It has no request tiers (Mesh-LLM/skippy#113)`.

### 4. How a model is split

- **Explicit pipeline-parallel layer stages (Skippy), not upstream `ggml-rpc-server`:** `skippy-coordinator::topology` plans contiguous layer cuts across admitted workers using measured VRAM, runtime headroom, KV/compute reserve, and transport latency (`Mesh-LLM/skippy`: `docs/ARCHITECTURE.md`, `docs/SKIPPY_SPLITS.md`; `Mesh-LLM/mesh-llm`: `mesh/crates/mesh-llm-host-runtime/src/inference/election.rs`).
- **Stage roles and transport:** Stage `0` owns the HTTP API frontend; downstream stages run `--worker-only` and expose only Skippy's internal generation-gated binary stage transport (`skippy-protocol`, failing closed on mixed generations). Across Mesh-LLM nodes, stage traffic travels over iroh QUIC stream type `0x02` (`TUNNEL`) and B2B tunnel port maps (`0x03` `TUNNEL_MAP`, `mesh/docs/design/DESIGN.md`).
- **Network constraint:** `mesh/docs/MESHES.md` explicitly distinguishes latency-tolerant `/v1` HTTP routing from split stage traffic, requiring verified direct LAN paths (`path_type=direct`, `observed_via_relay=false`) before collecting split performance numbers.

### 5. What authenticates a node (and access-control requirements for Part 2)

Read carefully before Part 2 (`mesh/docs/MESHES.md`, `mesh/docs/design/DESIGN.md`):

- **Default join token is NOT authorization:** `mesh/docs/MESHES.md` states explicitly that the default join/invite token encodes endpoint identity and addresses only — it is **connectivity material, not a bearer authorization credential**. QUIC encrypts packets in transit (so iroh relays cannot read prompts or activations), but encryption alone does not restrict membership.
- **Default discovery is public Nostr + managed iroh relays:** Unless overridden, Mesh-LLM contacts Nostr relays and managed iroh relays. Passing `--mesh-discovery-mode mdns` (and omitting `--publish`) keeps startup LAN-only with no Nostr relays, no public iroh relays, and no STUN probing (`mesh/docs/MESHES.md`).
- **Controlled private admission requires owner keys + `allowlist`:** The default trust policy is `off`. Private membership requires creating an Ed25519 owner keystore (`mesh-llm auth init` → `~/.mesh-llm/owner-keystore.json`), signing nodes (`mesh-llm auth sign-node`), adding trusted owner IDs (`mesh-llm auth trust add <owner-id>`), and enforcing **`--trust-policy allowlist`** (note that `require-owned` only checks that a peer has *some* valid owner signature, NOT that the owner is in your allowlist!).
- **Optional creation-time `[mesh_requirements]`:** Requirement-aware meshes bind immutable creation-time policy (node-version bounds, protocol-generation bounds, `require_signed_gossip = true`, and/or `require_release_attestation = true`) into the `mesh_id` hash and issue signed bootstrap tokens. Release attestation proves build provenance of a packaged binary only — not remote runtime integrity.
- **HTTP API listener:** Local OpenAI API binds `127.0.0.1:9337` by default (`--listen-all` widens it; do not pass `--listen-all` in Part 2).

### 6. Which systems and GPU backends it runs on

- **Operating systems:** macOS (Apple Silicon Homebrew tap `Mesh-LLM/tap/mesh-llm` + installer script; requires clearing macOS Local Network privacy authorization on every participating Mac for same-LAN joins), Linux (Ubuntu/Arch packages, OCI images, systemd service; use `--bind-ip` on multi-interface/Docker hosts to avoid `172.17.0.1` bridge races), and Windows (native PowerShell installer `mesh-llm.exe` + Start menu console + optional WSL2) (`README.md`, `mesh/docs/USAGE.md`, `mesh/docs/MESHES.md`).
- **Compute backends (via Skippy dynamic native runtime):** Apple Metal, NVIDIA CUDA, AMD ROCm, Vulkan, and CPU (`Mesh-LLM/skippy`: `README.md`).

## Design 0064 D3 Comparison Table

Comparison against OxideSwarm's planned model items ([design 0038](../../docs/design/0038-large-language-model-inference.md), [design 0056](../../docs/design/0056-frontier-program.md), [design 0061](../../docs/design/0061-first-application-model-tunnel.md), [design 0062](../../docs/design/0062-model-weights-into-remote-memory.md), [design 0067](../../docs/design/0067-multi-node-llm-serving-and-admission.md)). Per `Q54`, no item is closed until the owner finishes Part 2; the final column states what Part 1 found.

| Planned item | Q54 gate? | What Mesh-LLM / Skippy already does | What is left for OxideSwarm (pending Part 2) |
|---|---|---|---|
| `LLM-1` Expert routing through local model servers | **Yes (Q54)** | Peer model routing and local-vs-remote dispatch over iroh QUIC (`network/proxy.rs`, `network/router.rs`) with one model per node and auto-routing by `model` field. | Likely **closable** after Part 2 if Mesh-LLM runs as a supervised service or standalone on the owner's machines; at most a short operator guide. |
| `LLM-6` OpenAI-compatible gateway (`llm serve`) | **Yes (Q54)** | Built-in OpenAI (`/v1/*`) and Anthropic Messages HTTP gateway on `127.0.0.1:9337`, routing across peers with gossiped admission states, cache affinity, and local reputation. | Likely **closable/narrowable** after Part 2, with two caveats: routed HTTP/1.1 forces `Connection: close` (no keep-alive routing), and Skippy `0.80.8` lacks interactive-vs-batch request tiers (`LLM-14`). |
| `LLM-12` Streaming weight runner (no file on target disk) | **Yes (Q54)** | **Not covered.** Skippy loads GGUF files or certified stage layer packages from local disk (`mmap`), not from an in-memory peer stream. | **Stays open** if `Q44` (zero weight file on target disk) stays required; could be narrowed or closed only if certified per-stage layer packages (`LAYER_PACKAGE_REPOS.md`) satisfy the owner instead. |
| `LLM-13` `llm push` tensor push + target cache | **Yes (Q54)** | **Different model.** Skippy distributes immutable stage layer packages via HF/bucket repositories (`skippy models package`/`certify`) with manifest and hash verification, not direct LAN push from a caller's local GGUF over an OxideSwarm tunnel. | **Stays open** if private/offline LAN weight push from one local GGUF without external package hosting is still needed; weigh after Part 2. |
| `LLM-2` Service tasks | Gated on `R21` | `mesh-llm setup --service` manages Mesh-LLM via OS service units (`systemd`/launchd/Windows), not via OxideSwarm's task scheduler. | **Still needed in OxideSwarm** if OxideSwarm supervises Mesh-LLM (or other long-running daemons like simulation worlds, design 0064 D5) as grid service tasks. |
| `LLM-3` Memory-aware placement for model services | Phase 18 | Skippy tracks VRAM/headroom/KV+compute reserves for its own placement (`skippy-coordinator::topology`, solo `VRAM >= model_size * 1.1`). | Covered inside Mesh-LLM for LLM workloads; OxideSwarm still wants `FEAT-9b` usable VRAM for general GPU/3D tasks. |
| `LLM-4` / `LLM-5` Split RPC tunnel & `llm up`/`down` | Phase 18 | Replaced by Skippy's generation-gated binary stage transport over iroh QUIC (`TUNNEL` `0x02`) + automatic split election (`election.rs`) or `skippy plan-split`. | Likely **superseded** if Part 2 confirms Skippy stage splits work reliably on macOS Metal + Windows CUDA over LAN. |
| `LLM-7` Model distribution (`llm pull`) | Phase 18 | Covered via HuggingFace catalog / certified stage layer packages (per-stage download), though without OxideSwarm's `SCALE-3` P2P blob transfer. | Narrowable to offline/LAN-only distribution if needed. |
| `LLM-8` Batch inference (`llm batch`) | Phase 18 | Not built into Mesh-LLM CLI as a resumable order-preserving JSONL batch shard runner. | **Still open** if resumable large JSONL batch runs are needed (can be a thin client over `127.0.0.1:9337/v1` or `oxideswarm shard`). |
| `LLM-9` / `LLM-10` / `LLM-11` Grid tunnel, usage records, balances | Phase 18 | Mesh-LLM has its own iroh QUIC tunnels, local request audit logging (`logging/`), and optional payment/wallet crates (`mesh-llm-payments`), separate from OxideSwarm's `ENROLL-1` member keys. | **Still needed** only if non-LLM services (e.g., Anima Engine or custom local endpoints) need OxideSwarm tunnels or unified OxideSwarm cluster accounting (`Q96`). |
| `LLM-14` Knee-point admission & interactive vs batch bands | Phase 18 (`Q61`) | Skippy `0.80.8` has `generation_concurrency`, `continuous_batching`, and coarse gossiped admission (`ACCEPTING`, `ACCEPTING_DEPRIORITIZED`, `REMOTE_PAUSED`), **but explicitly has no interactive-vs-batch request tiers** (`Mesh-LLM/skippy#113` noted in `Cargo.toml`). | **Still open** (or wait for upstream `Mesh-LLM/skippy#113`) for interactive-vs-batch priority bands (`Q61`). |
| `LLM-15` Spike: Laya fast router | Phase 18 | Mesh-LLM already ships `meshllm/laya-multilingual-F16-GGUF` as the small-node default serving `/systemone` typed decisions (`mesh/docs/MESHES.md`). | Part 2 can evaluate Mesh-LLM's `/systemone` endpoint directly instead of building a separate wrapper first. |

## Owner Handoff Checklist for R21 Part 2

Before letting Mesh-LLM listen beyond loopback on two machines (outside the OxideSwarm grid):

1. **Keep discovery LAN-only and unpublished:** pass `--mesh-discovery-mode mdns`, do **not** pass `--publish`, and do **not** pass `--listen-all` (keeps HTTP API on `127.0.0.1:9337`).
2. **Enforce owner allowlisting (not default `off`):** run `mesh-llm auth init` on the owner's primary machine, sign each participating node, register the owner ID with `mesh-llm auth trust add <owner-id>`, and enforce `mesh-llm auth trust policy allowlist` (or `--trust-policy allowlist`). Optionally enable `--require-signed-gossip` at mesh creation.
3. **Avoid secrets in `argv`:** place the join token in `~/.mesh-llm/invite.token` (`--join-file` / `MESH_LLM_JOIN_FILE`) rather than `--join <token>` on the command line.
4. **macOS preflight & path check:** clear macOS Local Network privacy for the exact signed `mesh-llm` binary, and confirm `path_type=direct` and `observed_via_relay=false` in `/api/status` before measuring single-node remote routing or a split run.
5. **Record the live run:** append the observed version, model, single-machine vs two-machine routing/split outcome, and `Q54` close/narrow decisions to this directory and [design 0064](../../docs/design/0064-research-of-2026-11-13-and-route.md).
