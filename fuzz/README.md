# Fuzz targets (LV-1, LV-18)

`cargo fuzz` (libFuzzer) targets for the parsers that read bytes from another machine, another
person or a file. LV-1 (`docs/BACKLOG.md`, spike R12 of design 0058) added the first three, which
read what a peer sends before authentication completes; LV-18 added four more for the parsers
design 0058 LV-1 lists as later targets. The crate is outside the Cargo workspace (`exclude` in the
root `Cargo.toml`) and has a `Cargo.lock` of its own; a normal `cargo build --workspace` does not
see it.

The targets call public functions, with two private-reader exceptions: `rusty_grid_master` has a
Cargo feature `fuzzing`, off by default, that compiles `store::fuzzing` (the journal and snapshot
readers on bytes in memory, and the encoders the store writes with) and `cold_results::fuzzing`
(the cold-result spill frame reader); and `rusty_grid_worker` has a `fuzzing` feature, off by
default, that compiles `control::fuzzing` (the local control IPC JSON request parser) and
`runner::checkpoint_fuzzing` (the `OXCP1` checkpoint reader). Only the fuzz crate turns these
features on; a normal build does not compile them. `rusty_grid_core` and
`rusty_grid_cli` have no `fuzzing` feature: their hooks are public items marked `#[doc(hidden)]`.
The two functions of the MCP reader,
`parse_request_line` and `parse_tool_call` in `rusty_grid_cli::mcp`, are `#[doc(hidden)] pub`:
`run_stdio_server` calls them, and they were cut out of it for `mcp_request_line`.

| Target | Input | What runs |
|---|---|---|
| `inbound_frame` | a byte stream | A `MessageTransport` over an in-memory stream reads it as `InboundMessage`, once per `WireCodec` (bincode, JSON), with a frame limit of 4096 bytes and at most 64 frames: the length prefix, the frame limit, the format byte dispatch and both decoders |
| `server_handshake` | one mode byte (even: v2 shared-secret handshake, odd: v3 Noise IK handshake), then the byte stream of the peer | `server_handshake` or `v3_server_handshake` against an in-memory stream, with a fixed test secret and a fixed test key. The clock is paused, so the 250 ms failure delay of a rejected peer costs no time |
| `tree_manifest` | the bytes of a manifest | `TreeManifest::decode`; a manifest that decodes must decode again after `encode` |
| `aead_record` | one mode byte, then (even) the byte stream of a peer without the key, or (odd) chunks `[len: u16 LE][op][plaintext]` | The encrypted record layer (format byte `0x04`) with record keys derived from a fixed test session key. Even: a server `MessageTransport` with encryption reads the stream as `InboundMessage` (frame limit 4096, at most 64 frames). Odd: the client side seals each plaintext, `op` keeps, damages, drops, replays or cuts the record, and `AeadReaderSession::decrypt_frame` must accept exactly the records that arrive intact and in order before the first bad one, return each plaintext unchanged, and refuse everything after the first bad one; the same records then go through the `MessageReader` of a split transport, which decodes them |
| `join_invite` | one mode byte (modulo 4), then the rest | 0: the text piped into `oxideswarm join` (`read_token`, then `InviteToken::decode` or `JoinToken::decode` by prefix). 1: the JSON payload of a join token; the target adds the base64url encoding and the integrity tag made with the secret the payload names. 2: the JSON payload of an invite; the target adds its checksum. 3: an `invite.oxs` file: `validate_invite_oxs_header`, then `decrypt_invite_oxs` with a fixed test passphrase when the header asks for at most 256 KiB and two passes of Argon2id. A token or invite that decodes must decode to the same value after `encode` |
| `store_journal` | one mode byte, then the rest | The readers of `master --state-dir` through `store::fuzzing`. Bit 0 picks `journal.bin` or `snapshot.bin`; bit 1 picks the whole file, or only what the frames carry, with the target writing the header, lengths and BLAKE3 hashes so that the bincode and JSON decoders behind the hashes are reached; bits 2 and 3 place the snapshot's generation against the journal's. The valid prefix a journal read reports must read again to the same records with no torn tail, accepted records written again by the store's encoder must read back equal, and so must an accepted snapshot |
| `mcp_request_line` | the bytes `oxideswarm mcp` reads from standard input | Cut into lines as the server reads them (at `\n`, one `\r` before it removed; reading stops at the first line that is not UTF-8, as the server's does). Each line goes to `parse_request_line`, the server's reader of one line (JSON, an object, `id`, `method`, `jsonrpc`, `params`); a `tools/call` request then goes to `parse_tool_call` (the `params` checks and `validate_tool_arguments`). No master and no network. An accepted request has `jsonrpc` `"2.0"`, a method, an `id` and `params` of an allowed JSON type, and written again as one line it reads back to the same request (requests with a float are left out: `serde_json` is built without `float_roundtrip`); an error response serializes and carries a code of the refusing step; an accepted tool call names a tool of `tools/list` |
| `discovery_rendezvous` | one mode byte (modulo 7), then the rest | Pre-auth LAN UDP discovery, WAN/LAN HTTP rendezvous, and Iroh P2P tickets (E4 / MA4): 0: `MasterBeacon::from_bytes`, `parse_probe`, `normalize_beacon_source`; 1: `sanitize_host_port`, `sanitize_http_origin`, `parse_rendezvous_url`; 2: `RendezvousLease` JSON + `verify` + `verify_key_signature`; 3: `verify_rendezvous_read_auth` (`X-OxideSwarm-Lease-Auth`) + `is_valid_lease_key`; 4: `parse_p2p_ticket`; 5: the HTTP replies to the two discovery probes (`parse_status_probe_response`, `parse_signed_probe_response`), whose beacon names a dialable address; 6: the reply to a rendezvous lookup (`parse_rendezvous_response`, never wider with a secret than without) and the reply `ox-mode dev status` reads from the local port |
| `agent_mesh_envelope` | one mode byte (modulo 5), then the rest | WebSocket hub & client parsers of `agent_mesh` (E4 / MA4): 0: `AgentMeshEnvelope::from_json_str` + `normalize_json_value` + JSON round-trip check; 1: `AgentGridBridge::handle_command` + `execute_command` across all 8 grid commands on a zero-I/O in-memory backend; 2: `validate_node_id`, `origin_is_loopback`, `is_p2p_ticket`, `master_requires_secret`, `normalize_master_addr`; 3: `verify_sha256` + `AgentMeshEnvelope::new_data_payload_chunks` chunked payload reassembly; 4: `AgentMeshEnvelope::new_data_payload` + `DataPayload` JSON decode |
| `update_manifest_and_sums` | one mode byte (modulo 8), then the rest | Self-update supply-chain parsers of `crates/cli/src/update/` (E4 / MA4): 0: `ReleaseMetadata` JSON decode + version/tag validation; 1: `SemVer::parse` + `UpdateHttpPolicy::from_override` + `validate_url`; 2: `decode_ed25519_signature` + `verify_sha256sums_signature` + `verify_sha256_equal`; 3: `lookup_expected_sha256` (`SHA256SUMS` line parser and duplicate-conflict rejection); 4: `validate_archive_entry_path`; 5: `extract_verified_binary` on arbitrary `.tar.gz` (tar/PAX header parser) and `.zip` payloads in an isolated per-process scratch directory; 6: `usb_kit::parse_sha256sums` (no path in a name, the list reads back); 7: the two hand-written HTTP response readers (`usb create` and `update`, chunked and redirects included): no body over the limit and the same answer however the bytes are split into reads |
| `peer_frames_and_extensions` | one mode byte (modulo 5), then the rest | Worker/client inbound wire frames, post-IK `ENROLL` confirmation, task extensions, and blob validators (E4 / MA4, closes Open Target #2): 0: `MasterMessage` & `ClientResponse` (`BlobReply`) decode across both `WireCodec`s; 1: `client_handshake` (v2) + `v3_client_handshake` (`Member`/`Enroll`) + `parse_v3_hello_body`; 2: live in-memory `v3_server_confirm_first_record` (raw and AEAD-sealed `Member`/`Enroll` with a completed handshake session key); 3: `Placement` + `Task::validate_extensions` (`Extension` limits, duplicate/zero IDs, critical unknowns); 4: `OutputPattern::parse`, `BlobId::from_hex`, `validate_blob_path`, `validate_symlink_target`, `validate_relative_sandbox_path`, `validate_task_inputs` |
| `pair_exchange` | one mode byte (modulo 5), then the rest | LAN short-code pairing (`oxideswarm invite --code` / `join --code`, design 0052, closes Open Target #1) via `rusty_grid_cli::pair::fuzzing`: 0: `run_inviter_on_io` (inviter-side SPAKE2 + HMAC + AEAD + `PairPendingNotice` over `FuzzIo`); 1: `run_joiner_on_io` (joiner-side SPAKE2 + HMAC + AEAD invite decryption over `FuzzIo`); 2: UDP port 8087 `PairDiscoveryQuery`/`PairDiscoveryReply` + `PairPendingNotice` JSON; 3: `PairCode::parse` (with round-trip check) + `parse_pair_host`; 4: HKDF session key derivation + ChaCha20-Poly1305 `open_aead` |
| `dashboard_json` | one mode byte (modulo 5), then the rest | Master HTTP/WS dashboard (`:8080`) parsers through `web_ui::fuzzing` and `web_ui::members::fuzzing` (E4 / MA4): 0: `SubmitTaskPayload` + `RunModePayload`; 1: `parse_discovery_probe_nonce` (`GET /api/discovery/probe?nonce=...` hex decoder, hardening `BUG-58`); 2: `/ws` WebSocket client text action JSON; 3: `ApproveMemberPayload`, `RenameMemberPayload`, and `CreateInvitePayload` (`deny_unknown_fields` + TTL/role/name bounds); 4: dashboard auth header/query extraction + RBAC route scope classification |
| `oxcp1_checkpoint` | one mode byte, then raw `OXCP1` bytes (even) or `[flags: u16 LE][entry_count: u32 LE][body]` (odd, wrapped with valid `OXCP1\x01` magic and BLAKE3 digest) | `rusty_grid_worker::runner::checkpoint_fuzzing::unpack_payload` against a clean scratch subdirectory (behind `rusty_grid_worker`'s opt-in `fuzzing` feature); asserts that unpacking untrusted checkpoint payloads never escapes the destination directory |
| `junit_xml` | raw bytes / UTF-8 XML plus a mode byte selecting shard statuses | `rusty_grid_cli::shard::junit::{decode_entities, parse_xml, merge_shard_junit_inputs}` across multi-shard completed/failed/timed-out/cancelled/error inputs, verifying that every merged XML document remains parseable by `parse_xml` |
| `plan_toml_lease` | UTF-8 text | `rusty_grid_cli::plan::parse_plan` (`.oxideswarm/plan.toml`) and `rusty_grid_cli::plan::fuzzing::fuzz_lease_inputs` (`git for-each-ref` RS/US record streams, direct `LeaseRecord` TOML bodies, `bound_lease`, `sanitize_inline`, and `validate_task_id`) |
| `worker_control_ipc` | raw line bytes | `rusty_grid_worker::control::fuzzing::{fuzz_control_parsers, fuzz_control_stream}` (behind `rusty_grid_worker`'s opt-in `fuzzing` feature): `ControlRequest`/`ControlResponse` JSON round-trips, `ControlHandle::handle_request` in memory, `parse_pause_until`, and `process_control_stream` over an in-memory `tokio::io::duplex` stream |
| `cold_results_spill` | one mode byte, then raw `OXCR` spill bytes (even) or raw bincode payload wrapped with a valid `OXCR` header and BLAKE3 digest (odd) | `rusty_grid_master::cold_results::fuzzing::{decode_raw, decode_with_valid_header}` exercising magic/version/length/BLAKE3 validation and `TaskResult::from_bincode_bytes` in memory |
| `worker_portal_request` | one mode byte (modulo 2), one flag byte, then the rest | The unauthenticated standby portal of a worker (`:8080`) through `client::portal_fuzzing`. 0: the request head, read in pieces whose size the flags set (bit 7 repeats the input past the 8 KiB limit): at most 9215 bytes are taken, the line is one trimmed line and the same however the stream is cut. 1: two strings, as the beacon and address strings the answers are built from: `master_from_beacon` names no loopback host to a remote visitor, the redirect adds no header of its own, the status body is JSON of the stated length |
| `mesh_loader` | the bytes of an AutoRig `input_mesh` | `autorig::detect_mesh_format` and `load_mesh_from_bytes` (GLB and OBJ; needs `rusty_grid_worker`'s `3d` feature): a mesh that loads has whole triangles over existing vertices, finite positions, normals and UVs that are absent or one per vertex, and sizes in proportion to the input |
| `task_output` | one mode byte (modulo 5), then the rest | What another machine's task printed or wrote: 0: `verify_gate`'s compiler JSON, libtest and nextest readers, `extract_failures` and the report cut to 4 KiB; 1: `pr_body::parse_verify_record(s)` and the Markdown table (no input adds a column or a row); 2: `validate_cargo_manifest_and_blobs` and the shard plans (every test in one shard); 3: the build-once helper's own source compiled into the target: its JSON reader against `serde_json`, its libtest reader and escapers; 4: progress and engine markers, `mapreduce`'s mapper output, the `logs` UTF-8 decoder against `from_utf8_lossy`, and `validate_glb_header` |

The in-memory stream, the paused-clock runtime, the chunk splitter and the fixed test secret, keys
and passphrase are in `src/lib.rs`. None of them is a real secret.

## Run them

`cargo-fuzz` needs `cargo install cargo-fuzz`. From the repository root:

```bash
cd fuzz
cargo fuzz build -s none                                   # builds every target
cargo fuzz run inbound_frame -s none -- -max_total_time=60 -max_len=4096
cargo fuzz run aead_record -s none -- -max_total_time=60 -max_len=4096
```

`-s none` turns the sanitizer off: the code is safe Rust, and it builds with a stable toolchain
(the local runs below used `cargo-fuzz` 0.13.2 with Rust 1.96.0 and no `RUSTC_BOOTSTRAP`). CI pins a
dated nightly instead, because that is what `cargo fuzz` documents (see the `fuzz` job in
`.github/workflows/ci.yml`).

On macOS the build of `iroh-relay` (a dependency of `rusty_grid_cli` and of `rusty_grid_master`
with its default features) fails since LV-18: it also declares a `cdylib`, and linking that
`cdylib` with the coverage instrumentation of `cargo fuzz` stops on undefined symbols of `core`
and `std`. The fuzz targets do not use that `cdylib`. Let the macOS linker accept it, with the
same flag for every `cargo fuzz` command (a different `RUSTFLAGS` rebuilds everything):

```bash
export RUSTFLAGS="-Clink-arg=-Wl,-undefined,dynamic_lookup"   # macOS only
```

The seven target binaries built this way have no undefined Rust symbols (`nm -u`). Linux links
shared libraries with undefined symbols by default and needs no flag.

`cargo fuzz run` writes the inputs it finds into `fuzz/corpus/<target>/`, next to the committed
seeds. To keep the seeds clean, pass a work directory first: the first corpus directory receives new
inputs, the others are only read.

```bash
cargo fuzz run tree_manifest -s none /tmp/work/tree_manifest corpus/tree_manifest -- -max_total_time=3600
```

## Seeds and regressions

- `corpus/<target>/` holds the seeds: valid encodings, written by
  `cd fuzz && cargo run --example gen_seeds` (every target) or
  `cargo run --example gen_seeds -- <target>...` (only those named): framed `WorkerMessage` and
  `ClientMessage` values in both codecs, the HELLO and the first Noise message of a real client, v1
  and v2 manifests, records sealed with the test session key (as a stream, and as chunks for each
  `op`), a join token with an address and one with a ticket, an invite, their JSON payloads, an
  `invite.oxs` at the default cost and one at a cheap cost made with the test passphrase, a journal
  with one record of each kind (whole, torn, header only, stale, and as payloads only),
  snapshots (whole, empty, and as JSON only), and MCP lines: `initialize`, `ping`, `tools/list`,
  the two notifications, a `tools/call` for each tool with arguments that pass
  `validate_tool_arguments` (four for `submit`: command, shell, GPU, compile, and one with a
  workspace), and lines refused at different steps.
- `regressions/<target>/` holds inputs that must never fail: hand-made malformed inputs, and every
  crash input a run finds, minimised. The CI job runs them first with
  `cargo fuzz run <target> fuzz/regressions/<target> -- -runs=0`. For the first three targets:
  frames with a length prefix far over the limit, a truncated frame, an unknown format byte, an
  authentication frame or an AEAD frame where a message is expected, a vector length that claims
  more than the input has. For `aead_record`: a record too short to hold a tag, a plain frame where
  a record is expected, a record with a changed tag, the second record first, a replayed and a cut
  record. For `join_invite`: a bare prefix, a token without a tag or with bad base64, an invite with
  a short checksum or two lines, payloads with a short secret, a master address with a space, no
  roles, an unknown role or a malformed id, and `invite.oxs` files that are truncated, have another
  magic, a cost out of bounds, more Argon2id lanes than the memory allows, or a changed tag. For
  `store_journal`: empty, short, all-zero and foreign headers, a store format of 99, records of an
  older protocol, a damaged first frame with valid frames after it (refused), a damaged last length
  check (cut as a torn tail), a frame over 64 MiB, a journal newer than its snapshot, payloads that
  are not records or claim `u64::MAX` entries, and snapshots with a wrong length, a length over the
  bound, a changed checksum, a cut frame header, or JSON that is not a snapshot. For
  `mcp_request_line`: blank lines, a NUL byte, nesting over the parser's depth limit and deep
  nesting inside tool arguments, a lone surrogate, control characters, a number out of range, an
  integer over `u64`, the largest float, a byte order mark, trailing characters, two `id` keys,
  bytes that are not UTF-8 before and after a request, two requests with CRLF, a `tools/call` with
  `"id": null` and one without an `id`, tool arguments that are an array, a tool name that is a
  number, and `submit` arguments refused by the validation (a workspace with `..`, a workspace with
  `files`, an unknown isolation level, an output pattern with `..`, negative cores).

## CI

The `fuzz` job (Linux) builds the targets on a pinned nightly (`nightly-2026-11-10`), runs the
inputs of `regressions/`, then fuzzes each target for 60 seconds on pull requests and pushes, and
for 10 minutes on the weekly schedule. A finding fails the job and uploads the crash input as the
artifact `fuzz-artifacts-<target>`: minimise it locally with `cargo fuzz tmin`, and add it to
`regressions/`. Since LV-18 the crate also builds `rusty_grid_master` and `rusty_grid_cli`, iroh
included, so the job's timeout is 40 minutes.

## One-hour record

Spike R12 of design 0058: each target for one hour, the three in parallel, `-jobs` and `-workers`
1 each, seeded with `corpus/<target>/`, `-max_len=4096`.

Date: 2026-11-17, 00:15 to 01:15 (UTC+7), `master` at `5d5b9df` plus this change. Machine: macOS
arm64 (Apple M5, 10 cores, on AC power); the three runs shared it. Tool: `cargo-fuzz` 0.13.2,
Rust 1.96.0 stable, `-s none`, no `RUSTC_BOOTSTRAP`. Command per target:
`cargo fuzz run <target> -s none <work dir> fuzz/corpus/<target> -- -max_total_time=3600 -max_len=4096`.

| Target | Executions | Per second | Coverage (`cov`, edges) | Features (`ft`) | Corpus at the end | Peak RSS | Crashes |
|---|---|---|---|---|---|---|---|
| `inbound_frame` | 24,456,793 | 6,791 | 3,401 | 8,052 | 2,424 inputs, 347 KB | 41 MB | 0 |
| `server_handshake` | 7,664,331 | 2,128 | 1,084 | 1,539 | 64 inputs, 2,276 B | 34 MB | 0 |
| `tree_manifest` | 34,622,030 | 9,614 | 665 | 1,711 | 368 inputs, 55 KB | 35 MB | 0 |

No crash, panic, timeout or out-of-memory in any run. `server_handshake` is the slowest because
every accepted HELLO runs a Noise `IK` step (X25519). Its coverage stops growing early: the proof
of the v2 handshake and the second Noise message need a MAC or key the fuzzer cannot guess
(by design: that is the authentication), so the bytes after the HELLO of an unauthenticated peer
are what these runs cover.

## Five-minute record (LV-18)

These are 5-minute runs, not one-hour runs: each new target for 300 seconds, the three in
parallel, `-jobs` and `-workers` 1 each, seeded with `corpus/<target>/`, `-max_len=4096`.

Date: 2026-11-18, 12:38:10 to 12:43:14 (UTC+7), `master` at `b486137` plus this change. Machine:
macOS 27.2.1 arm64 (Apple M5, 10 cores, 32 GB, on AC power); the three runs shared it with other
builds and tests (load average 8 to 21 when they started), so the rates are lower than an idle
machine gives. Tool: `cargo-fuzz` 0.13.2, Rust 1.96.0 stable, `-s none`, no `RUSTC_BOOTSTRAP`, with
the macOS `RUSTFLAGS` above. Command per target, from `fuzz/`:
`cargo fuzz run <target> -s none <work dir> corpus/<target> -- -max_total_time=300 -max_len=4096`.

| Target | Executions | Per second | Coverage (`cov`, edges) | Features (`ft`) | Corpus at the end | Peak RSS | Crashes |
|---|---|---|---|---|---|---|---|
| `aead_record` | 967,987 | 3,215 | 2,770 | 6,234 | 1,466 inputs, 159 KB | 49 MB | 0 |
| `join_invite` | 682,365 | 2,266 | 2,140 | 5,776 | 1,859 inputs, 110 KB | 51 MB | 0 |
| `store_journal` | 910,478 | 3,024 | 3,785 | 7,598 | 2,207 inputs, 596 KB | 51 MB | 0 |

No crash, panic, failed assertion, timeout or out-of-memory in any run, and no file in
`artifacts/`. The round-trip and record-layer assertions held for every input.

`mcp_request_line` ran later on its own, the same way: 2026-11-18, 15:04:55 to 15:09:57 (UTC+7),
`master` at `3a0f7c5` plus its change, same machine and tool, with other builds and tests on the
machine (load average 11 when it started, 3.5 at the end). Command, from `fuzz/`:
`cargo fuzz run mcp_request_line -s none <work dir> corpus/mcp_request_line -- -max_total_time=300 -max_len=4096`.

| Target | Executions | Per second | Coverage (`cov`, edges) | Features (`ft`) | Corpus at the end | Peak RSS | Crashes |
|---|---|---|---|---|---|---|---|
| `mcp_request_line` | 1,752,586 | 5,822 | 1,838 | 6,713 | 1,672 inputs, 319 KB | 53 MB | 0 |

No crash, panic, failed assertion, timeout or out-of-memory, and no file in `artifacts/`. Every
accepted request read back the same after it was written again, and every accepted tool call named
a tool of `tools/list`.

## Thirty-minute record (E4 / MA4)

Six additional network-facing targets were added for E4 (`MA4`) to cover every network-facing
untrusted-byte parser on `master`, closing both original LV-1 open targets (`pair_exchange` and
`peer_frames_and_extensions`). Each target ran for 1,800 seconds (`30` minutes) on
`nightly-2026-11-10` with ASan (`-max_total_time=1800 -max_len=4096 -print_final_stats=1`, macOS
arm64 Apple M5, 10 cores, 32 GB, AC power, with the macOS `RUSTFLAGS` above) on 2026-12-13 UTC
(`master` at `ee498e97` plus the target change):

| Target | Executions | Per second | Coverage (`cov`, edges) | Features (`ft`) | Corpus at the end | Peak RSS | Crashes |
|---|---|---|---|---|---|---|---|
| `discovery_rendezvous` | 6,608,589 | 3,669 | 8,089 | 25,295 | 6,682 inputs, 1,226 KB | 682 MB | 0 |
| `agent_mesh_envelope` | 4,134,974 | 2,295 | 6,798 | 17,030 | 3,363 inputs, 321 KB | 638 MB | 0 |
| `update_manifest_and_sums` | 3,188,362 | 1,770 | 6,408 | 22,765 | 4,776 inputs, 541 KB | 663 MB | 0 |
| `peer_frames_and_extensions` | 2,099,484 | 1,165 | 10,021 | 21,942 | 3,626 inputs, 454 KB | 308 MB | 0 |
| `pair_exchange` | 4,022,493 | 2,233 | 3,906 | 10,209 | 2,538 inputs, 140 KB | 809 MB | 0 |
| `dashboard_json` | 5,392,447 | 2,994 | 4,064 | 12,016 | 4,027 inputs, 236 KB | 746 MB | 0 |

Total: **25,446,349** executions across all six targets, **0** crashes, panics, failed assertions,
timeouts, or OOMs, and no file in `artifacts/` (with `BUG-58` fixed before the `dashboard_json`
30-minute run).

## 30-minute ASan record (E4 Tier-2)

Each of the five Tier-2 harnesses (`oxcp1_checkpoint`, `junit_xml`, `plan_toml_lease`,
`worker_control_ipc`, `cold_results_spill`) ran for 30 minutes (`-max_total_time=1800
-max_len=4096`) under AddressSanitizer on macOS arm64 (Apple M5, 10 cores, 32 GiB RAM,
`nightly-2026-11-10`, at most two targets concurrent) on 2026-12-13 (`17:03–18:34 UTC`):

| Target | Executions | Per second | Coverage (`cov`, edges) | Features (`ft`) | Final corpus | Peak RSS | Crashes |
|---|---:|---:|---:|---:|---|---:|---:|
| `oxcp1_checkpoint` | 4,896,863 | 2,718 | 1,254 | 4,844 | 706 inputs, 71 KB | 484 MB | 0 |
| `junit_xml` | 3,502,788 | 1,944 | 1,296 | 5,182 | 1,226 inputs, 297 KB | 571 MB | 0 |
| `plan_toml_lease` | 4,020,125 | 2,232 | 3,308 | 15,598 | 4,020 inputs, 729 KB | 634 MB | 0 |
| `worker_control_ipc` | 6,502,387 | 3,610 | 4,616 | 11,306 | 2,482 inputs, 174 KB | 500 MB | 0 |
| `cold_results_spill` | 5,984,634 | 3,322 | 591 | 1,566 | 164 inputs, 59 KB | 137 MB | 0 |

24,906,797 combined executions; 0 crashes, 0 panics, 0 ASan violations, 0 directory escapes, and
0 files in `artifacts/`.

## Five-minute ASan record (E4, last parsers)

One target at a time, `-max_total_time=300 -max_len=4096`, AddressSanitizer, macOS arm64,
`nightly-2026-11-10`, 2026-12-23:

| Target | Executions | Coverage (`cov`, edges) | Features (`ft`) | Crashes |
|---|---:|---:|---:|---:|
| `task_output` | 444,891 | 8,317 | 31,347 | 0 |
| `discovery_rendezvous` | 688,778 | 7,328 | 17,883 | 0 |
| `update_manifest_and_sums` | 578,199 | 6,743 | 18,496 | 0 |

`task_output` found, before these runs, that a backslash before a pipe broke out of a table cell of
`pr-body` (`regressions/task_output/cell_backslash_pipe`). Writing its properties showed two more: a
`[PROGRESS: nan]` marker passed as progress, and the build-once helper recursed without limit on
nested JSON (`progress_nan`, `helper_deep_json`).

## Findings

None in the first hour of each LV-1 target, none in the five minutes of each LV-18 target, and
none in the 30-minute ASan runs of the five E4 Tier-2 targets. Developing `dashboard_json`
uncovered `BUG-58`: `crates/master/src/web_ui.rs::hex_decode` (used by unauthenticated
`GET /api/discovery/probe?nonce=...`) sliced `&text[i..i + 2]` without verifying ASCII hex digits
first, panicking on 32-byte multi-byte UTF-8 nonces and accepting leading `'+'` signs. Both are
fixed and locked in `fuzz/regressions/dashboard_json/` and unit tests. Every target of the table
above runs in the CI `fuzz` matrix (60 s per PR/push, 10 min weekly).

`mesh_loader` needed a fix before it could assert its properties: a GLB with an index past the last
vertex, a partial triangle or a non-finite position loaded, and the rigged export then wrote it on.
The loader now refuses these (`fuzz/regressions/mesh_loader/glb_*`).
`worker_portal_request` found that `sanitize_http_origin` accepted a host with a stray `]`
(`http://localhost]:8080`); fixed, `fuzz/regressions/worker_portal_request/origin_stray_bracket`.

## Coverage of untrusted input (E4)

Clause E4 of design 0088: every parser of untrusted bytes is fuzzed in CI. The table lists the
places in `crates/*/src` where bytes of a peer, of a file from another machine, of a task's output
or of an HTTP reply are read, found by searching for the entry points (listeners, connects,
`read_to_end`, `read_line`, `from_slice`, `from_str`, splitting and codecs). Check a new reader
against it and add a row.

| Bytes from | Reader (`crates/`) | Target |
|---|---|---|
| Cluster peers: frames, both handshakes, record layer | `core` `protocol`, `cluster_auth`, `noise_auth` | `inbound_frame`, `server_handshake`, `aead_record`, `peer_frames_and_extensions` |
| Task extensions, placement, blob ids, paths, manifests | `core` `task`, `placement`, `blob` | `peer_frames_and_extensions`, `tree_manifest` |
| LAN discovery, rendezvous, P2P tickets, HTTP probe replies | `core/discovery`, `core/transport`, `master/rendezvous` | `discovery_rendezvous` |
| LAN pairing | `cli/pair` | `pair_exchange` |
| Invites, join tokens, `invite.oxs` | `cli/join`, `members_cmd`, `usb_kit` | `join_invite` |
| Release host: JSON, HTTP replies, `SHA256SUMS`, signature, archives | `cli/update`, `cli/usb_kit` | `update_manifest_and_sums` |
| Dashboard HTTP and WebSocket requests | `master/web_ui`, `auth` | `dashboard_json` |
| Unauthenticated worker portal | `worker/client/portal` | `worker_portal_request` |
| Worker control socket | `worker/control` | `worker_control_ipc` |
| Agent Mesh envelopes, origins, bridge command values, chunks | `agent_mesh` | `agent_mesh_envelope` |
| MCP client on standard input | `cli/mcp` | `mcp_request_line` |
| Task files: checkpoint, `input_mesh`, JUnit XML | `worker/runner/checkpoint`, `worker/autorig`, `cli/shard` | `oxcp1_checkpoint`, `mesh_loader`, `junit_xml` |
| Task output: verify logs and records, build manifest, helper's JSON, markers, mapper lines, live log, `.glb` header | `cli` `verify_gate`, `pr_body`, `cargo_build_once*`, `cli_app`; `master/mapreduce`; `worker/gen3d/runner` | `task_output` |
| Plan file and lease refs fetched from a git remote | `cli/plan` | `plan_toml_lease` |
| State files a restarted process reads back | `master/store`, `cold_results` | `store_journal`, `cold_results_spill` |

Read without a target:

| Reader | Why none |
|---|---|
| `serde` only, no parsing of its own: result JSON in `cli/mcp/submit_support` and `master/mapreduce`, `core/mapreduce` shard output, `members`, `action_cache`, `workspace` state, configuration files | Low value: the decoder is `serde_json` or `toml`; the sources are size-capped frames or the process's own files |
| `master/otel`: status line of the collector's reply | The operator's own collector; one bounded read, `split_whitespace`, no slicing |
| `link:<kind>:<rtt>` worker tags (`cli/doctor`, `cli_app/tasks`, `master/web_ui`) and `doctor`'s first output line | One `split_once` or `lines().next()`; no slicing |
| Output of local programs and host files (`git`, `schtasks`, `tasklist`, `/proc`, `sysfs`, the tray's child process, `blender` progress lines, which `task_output` covers) | Same machine and user |
| `worker/runner::restore_builtin_hash_checkpoint` | `serde_json`, or two integers after a length check |
| Secret, key and identity files; command-line flags and addresses | The operator's own |
| Agent Mesh executor and capture buffers (`worker/runner/capture`) | Bytes are kept or cut, not parsed |

Outside Rust, the shell and PowerShell `kit.json` reader in `packaging/usb/install.{sh,ps1}` is
covered by `tests/test_launcher_scripts.py`.
