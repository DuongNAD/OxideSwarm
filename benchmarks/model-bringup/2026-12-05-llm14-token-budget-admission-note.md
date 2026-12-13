# Phase 6 Research Note: `LLM-14` Content-Blind Token-Budget Admission and Two-Band Queuing

- **Date:** `2026-12-05`
- **Baseline `master` commit audited:** `688ecfeb` (post-`v0.4.7`, protocol `10`, store format `4`)
- **Related records:** [design 0067](../../docs/design/0067-multi-node-llm-serving-and-admission.md) (`D1`, `Q61`), [design 0061](../../docs/design/0061-first-application-model-tunnel.md) (`G3`, `D4` `LLM-9`), [Session 8 `R22` record](results/2026-11-16-r22-windows-rtx5060ti.json), [benchmarks/model-bringup/README.md](README.md)
- **Scope:** Research and design analysis only. Adds zero production code, zero wire changes, and zero `docs/BACKLOG.md` status edits (Phase 18 stays gated behind `0.5.0`, `R21`, and `APP-1` per [docs/ROADMAP.md](../../docs/ROADMAP.md)).

## 1. Why request-count admission alone fails (`Q61` / Session 8 evidence)

Decision `Q61` (accepted 2026-11-24 in [design 0067](../../docs/design/0067-multi-node-llm-serving-and-admission.md)) incorporates the critical failure mode observed in Session 8 ([2026-11-16-r22-windows-rtx5060ti.json](results/2026-11-16-r22-windows-rtx5060ti.json), `llama-server` build `b12428`, `Qwen2.5-Coder-7B-Instruct Q4_K_M`, RTX 5060 Ti 16 GiB, `-c 131072 --parallel 32 --kv-unified --metrics`):

| Workload (`prompt / max_out` tokens) | `C` | Aggregate output (`tok/s`) | Per-user (`tok/s`) | TTFT avg / p90 (`ms`) | ITL avg / p90 (`ms`) | Mean output tokens (min-max) | `requests_deferred` max | Estimated active KV pool (`C x (prompt + out)`) |
|---|---:|---:|---:|---:|---:|---|---:|---:|
| `chat` (`1000 / 256`, `n_tokens_max=1284`) | `1` | `73.72` | `78.32` | `214.9 / 297.6` | `12.77 / 12.93` | `256.0` (`256-256`) | `0` | `1,284` (`1.0%`) |
| `chat` | `8` | `363.53` | `52.13` | `641.9 / 1180.0` | `19.55 / 22.77` | `255.99` (`255-256`) | `0` | `10,272` (`7.8%`) |
| `chat` | `16` | **`423.68`** | `31.88` | `1198.2 / 1896.7` | `33.18 / 38.61` | `255.64` (`205-256`) | `0` | `20,544` (`15.7%`) |
| `chat` | `32` | `379.84` | `13.09` | `1609.8 / 2284.5` | `78.13 / 84.23` | `255.99` (`255-256`) | `0` | `41,088` (`31.3%`) |
| `coding` (`4000 / 512`, `n_tokens_max=4540`) | `1` | `68.71` | `75.46` | `676.2 / 926.5` | `13.25 / 13.43` | `512.0` (`512-512`) | `0` | `4,540` (`3.5%`) |
| `coding` | `4` | `165.09` | `47.97` | `1549.2 / 1921.0` | `21.24 / 23.53` | `510.25` (`443-512`) | `0` | `18,160` (`13.9%`) |
| `coding` | `8` | **`202.49`** | `28.95` | `2153.1 / 2780.3` | `35.34 / 38.29` | `512.0` (`512-512`) | `0` | `36,320` (`27.7%`) |
| `coding` | `16` | `193.67` | `13.56` | `3606.9 / 3021.7` | `75.66 / 79.09` | `511.29` (`406-512`) | `0` | `72,640` (`55.4%`) |
| `coding` | `32` | `33.69` | `2.88` | `27641.6 / 54727.2` | `508.38 / 648.63` | **`68.0` (`37-99`)** | **`0`** | `131,104 > 131,072` (`100.0%` overflow) |

Three operational facts follow directly from those measurements:

1. **Silent truncation with HTTP 200 and zero `requests_deferred`.** At `coding C = 32`, `32 x (4,029 prompt + 68 generated) = 131,104` tokens hit the `-c 131072` unified KV pool. `llama-server` did not defer requests (`requests_deferred_max = 0`), did not return HTTP 429/503 (`request_error_rate_pct = 0.0`), and omitted the final usage block while cutting answers short to `37-99` of `512` tokens (`-83.4%` output throughput vs `C = 8` peak). Any admission controller that relies only on `llamacpp:requests_deferred > 0` or HTTP error counts is blind to this collapse.
2. **Workload-dependent knee (`C_opt`).** The aggregate throughput knee is `C_opt = 16` for `chat` (`1,284` tokens/req) but `C_opt = 8` for `coding` (`4,540` tokens/req). A single static `max_inflight = 16` tuned for `chat` still pushes `coding` past its knee (`ITL p90` doubles from `38.29 ms` to `79.09 ms`, max TTFT spikes to `25.0 s`).
3. **Interactive SLO ceiling (`< 25 ms/token` p90 ITL).** The interactive target from [design 0067](../../docs/design/0067-multi-node-llm-serving-and-admission.md) D1 (`< 25 ms/token`) held up to `C = 8` for `chat` (`p90 = 22.77 ms`) and `C = 4` for `coding` (`p90 = 23.53 ms`).

## 2. Content-blind token-budget accounting (`design 0061` G3 constraint)

[Design 0061](../../docs/design/0061-first-application-model-tunnel.md) `G3` forbids the master from reading prompt text or model outputs. To enforce `Q61`'s token-pool cap without breaking `G3`, admission accounting must split cleanly between the **client-local tunnel/gateway endpoint** (which already holds the cleartext HTTP request on the user's own machine before Noise/AEAD encryption) and the **master admission coordinator** (which receives only integer scalars):

1. **Declared token reservation on tunnel/request open (`reserve_tokens: u32`).**
   - When the local `LLM-9` / `LLM-6` client proxy accepts an OpenAI-compatible HTTP request on `127.0.0.1`, it computes a conservative integer reservation locally without forwarding any prompt bytes to the master:
     - `prompt_tokens_est = ceil(utf8_prompt_bytes / 3)` (conservative upper bound for English/code/UTF-8 BPE; `utf8_prompt_bytes` is known directly from the JSON `messages`/`prompt` fields or `Content-Length`), and
     - `out_tokens_cap = min(max_completion_tokens or max_tokens or service_default_max_out, service_max_out)`.
     - `reserve_tokens = min(prompt_tokens_est + out_tokens_cap + safety_margin, service_n_ctx)`.
   - Only the 4-byte integer `reserve_tokens` and the closed enum `band: Interactive | Batch` travel to the master in the admission request; prompt text stays end-to-end encrypted inside the tunnel payload (or direct peer fast rail in `D4` / `Q63`).
2. **Engine-agnostic static pool ceiling (`pool_tokens: u32`) + safety reserve.**
   - Each worker advertising `--serve <NAME>=127.0.0.1:<PORT>` declares its configured KV token pool (`--serve-ctx-tokens <N>`, matching `llama-server -c <N>` or vLLM's KV capacity) and slot ceiling (`--serve-max-inflight <C>`, matching `--parallel` or measured `C_opt`).
   - Admission enforces a usable token ceiling `effective_pool_tokens = floor(pool_tokens * 0.90)` (leaving 10% headroom for tokenizer variance and system prompts) so the sum of reserved tokens across all admitted requests never reaches `pool_tokens`.
   - Sanity check against Session 8 (`pool_tokens = 131,072`, `effective_pool_tokens = 117,964`):
     - At `coding` (`~4,540` tokens/req): `floor(117,964 / 4,540) = 25` hard KV cap (preventing the `C = 32` truncation cliff even if `max_inflight` were misconfigured high), while the knee cap `C_opt = 8` (`36,320` tokens = `30.8%` of effective pool) keeps ITL inside the rising curve.
     - At `chat` (`~1,284` tokens/req): `C_opt = 16` uses `20,544` tokens (`17.4%` of effective pool), well below truncation.
     - Mixed workload (`4` interactive `chat` + `batch` `coding` agents): if a 32k-token single coding prompt arrives, its `reserve_tokens` (`~32,512`) immediately occupies `27.6%` of the pool so the admission controller admits at most `2-3` concurrent 32k prompts instead of `8` -- something a request-count cap (`C_opt = 8`) alone would get catastrophically wrong (`8 x 32k = 256k > 131k`).
3. **Engine loopback `/metrics` as a closed-loop tripwire, never the sole guard.**
   - **vLLM:** poll `vllm:kv_cache_usage_perc` -> `kv_usage_permille: u16` (`0..=1000`) and delta `vllm:admission_rejections_total` -> `deferred_or_rejected: u32`. Trip admission pause for `batch` at `kv_usage_permille >= 800`, and for `interactive` at `kv_usage_permille >= 900` or `deferred_or_rejected > 0`.
   - **`llama-server`:** poll `llamacpp:requests_processing`, `llamacpp:requests_deferred`, and `llamacpp:n_busy_slots_per_decode`. Because Session 8 proved `requests_deferred` stays `0` during unified-KV truncation, `llama-server` relies primarily on the declared `reserve_tokens <= effective_pool_tokens` budget plus `requests_processing < max_inflight`, treating `requests_deferred > 0` as an additional backpressure tripwire.

## 3. Two-band (`Interactive` vs `Batch`) admission contract

Combining both slot and token budgets gives a minimal deterministic rule per worker service instance `w`:

| Parameter | Meaning | Recommended default (calibrated to Session 8) |
|---|---|---|
| `max_inflight` | Hard concurrent request ceiling on worker `w` | Measured `C_opt` (`8` for coding-heavy 16 GiB worker; `16` for short-chat worker) |
| `batch_slot_cap` | Max slots usable by `Batch` requests (`< max_inflight`) | `max(1, floor(0.75 * max_inflight))` (e.g., `6` when `max_inflight = 8`, reserving `2` immediate slots for `Interactive`) |
| `effective_pool_tokens` | Usable KV token pool (`floor(0.90 * pool_tokens)`) | `117,964` for `-c 131072` |
| `batch_token_cap` | Max pool tokens usable by `Batch` requests | `floor(0.75 * effective_pool_tokens)` (reserving `25%` of KV pool for arriving `Interactive` turns) |
| `max_queue_wait_secs` | Bounded FIFO wait before returning explicit `503 Service Unavailable` with `Retry-After` | `30 s` (`Interactive`), `120 s` (`Batch`) |

**Admission predicate when worker `w` has live state `(inflight_total, inflight_batch, tokens_total, tokens_batch, kv_permille, deferred_delta)`:**

- **`Interactive` request `(reserve_tokens)` is admitted iff:**
  1. `inflight_total + 1 <= max_inflight`, AND
  2. `tokens_total + reserve_tokens <= effective_pool_tokens`, AND
  3. `deferred_delta == 0` and `kv_permille < 900` (when engine metrics are present).
- **`Batch` request `(reserve_tokens)` is admitted iff:**
  1. `inflight_total + 1 <= max_inflight` AND `inflight_batch + 1 <= batch_slot_cap`, AND
  2. `tokens_total + reserve_tokens <= effective_pool_tokens` AND `tokens_batch + reserve_tokens <= batch_token_cap`, AND
  3. No `Interactive` waiter is queued for the same model service (strict head-of-line priority for `Interactive`, bounded by an anti-starvation aging counter or quantum if continuous `Interactive` bursts exceed `N` consecutive admissions), AND
  4. `deferred_delta == 0` and `kv_permille < 800` (when engine metrics are present).
- **Release on stream end or disconnect:** `inflight_*` and `tokens_*` decrement inside an RAII lease guard dropped on response completion, client cancel, or worker disconnect, preventing leaked token reservations after mid-stream failures (matching `APP-1` Part B step 2 disconnect semantics).

## 4. Mapping onto existing `master` primitives (`688ecfeb`)

Auditing `crates/master/src/` on `688ecfeb` shows which existing primitives can be reused directly vs what new state `LLM-14` needs once Phase 18 opens:

| Existing file (`688ecfeb`) | Reusable primitive | Gap for `LLM-14` |
|---|---|---|
| `crates/master/src/fair_share.rs` (`L17-90`) | `SubmitterId` + `FairShareQueues` WRR ordering across concurrent submitters | Reuse the WRR pattern across submitters **within** the `Batch` wait queue so one coding agent opening 16 parallel requests cannot starve another agent or classroom student (`EDU-1`), while keeping `Interactive` in a separate priority queue ahead of `Batch`. |
| `crates/master/src/metrics.rs` (`L1-90`) | Closed-label Prometheus text 0.0.4 exposition (`PROMETHEUS_CONTENT_TYPE`, `Histogram`, `TaskRateWindow`) | Add bounded closed-label series (`band="interactive"|"batch"`, `outcome="admitted"|"queued"|"rejected_timeout"|"rejected_too_large"`) for admission queue depth, admission wait latency histogram, and active reserved token ratio -- never emitting model names or prompt metadata as unbounded labels. |
| `crates/master/src/speed.rs` (`L290-320`) | `SpeedBook` per-worker EMA tracker | Keep `SpeedBook` for discrete compute tasks; model routing across multiple matching workers should select the eligible worker with the lowest `max(inflight_total / max_inflight, tokens_total / effective_pool_tokens)` (least-loaded KV/slot headroom), breaking ties by link kind (`TcpLan` / `QuicDirect` ahead of `QuicRelay` via `classify_worker_link` in `metrics.rs:48`). |
| `crates/core/src/protocol.rs` | Protocol `10` (`PROTOCOL_VERSION_CURRENT = 10`, one-version window `9..=10`) | Zero wire changes today. When `LLM-9` + `LLM-14` enter implementation in a future protocol bump (post-protocol 11), worker heartbeats or service advertisements need optional numeric scalars (`active_requests`, `deferred_or_rejected`, `kv_usage_permille`, `pool_tokens`, `max_inflight`) across both `Human*` and `Binary*` mirrors (never `skip_serializing_if` on bincode types). |

## 5. Verification blueprint for `LLM-14`'s "Done when"

When `LLM-14` exits `Design only` after `0.5.0`, `R21`, and `APP-1`, its failing-first integration test suite should verify five concrete invariants without wall-clock sleep assertions (per `AGENT_RULES.md` / `TEST-36`):

1. **Slot ceiling under `C = 32` burst:** 32 concurrent `Batch` callers hit a stub service configured with `max_inflight = 8`, `batch_slot_cap = 6`; assert peak concurrent in-flight at the stub is `<= 6`, all 32 complete (`0` dropped), and queue depth returns to `0`.
2. **Token-pool ceiling prevents silent truncation:** 8 concurrent `Batch` callers each declaring `reserve_tokens = 32_768` hit a service with `pool_tokens = 131_072` (`effective_pool_tokens = 117_964`, `batch_token_cap = 88_473`); assert peak concurrent in-flight is `<= 2` (`2 x 32,768 = 65,536 <= 88,473`, whereas `3 x 32,768 = 98,304 > 88,473`) despite `batch_slot_cap = 6`.
3. **Strict `Interactive` bypass:** while 6 `Batch` requests hold `batch_slot_cap = 6` and 10 more `Batch` requests sit queued, an `Interactive` request arrives; assert it enters one of the 2 reserved slots (`inflight_total` moves `6 -> 7 <= 8`) and completes ahead of all 10 queued `Batch` requests (assert ordering via deterministic barrier channels, never wall-clock timers).
4. **Oversized single request fast-fail:** a request whose `reserve_tokens > effective_pool_tokens` fails immediately with an explicit structured error (`413` / `context_limit_exceeded`) instead of deadlocking forever in the queue.
5. **RAII leak-free release on abrupt disconnect:** aborting an in-flight client stream or dropping the worker connection releases both its slot and its `reserve_tokens` so the next queued waiter admits immediately.
