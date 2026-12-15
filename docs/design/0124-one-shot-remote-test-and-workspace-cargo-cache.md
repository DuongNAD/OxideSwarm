# 0124: One-shot `oxideswarm test` and writable workspace Cargo cache under `--isolation fs`

Status: Proposed (Owner decision after 0.5.0; design draft only — no code before W4 / Q116 lift)
Created: 2026-12-15    Updated: 2026-12-15

## Summary

Stranger walkthroughs on macOS and Windows 11 (`DEMO-1` / `DEMO-4` / `DEMO-6`, `2026-12-15`) showed that offloading `cargo test` to a second machine works end-to-end with zero wire changes, but two recurring rough edges trip newcomers: (1) typing a 7-flag `oxideswarm submit --workspace ... --require-tool cargo --wait -- cargo test` invocation after checking `oxideswarm workers --json`, and (2) running any outside crate (such as `ripgrep 16.0.0`) under `--isolation fs` fails immediately when Cargo tries to download uncached dependencies into the read-only host `CARGO_HOME`. This design proposes the smallest `0.5.x` client/worker ergonomics change — a thin `oxideswarm test` client subcommand, an opt-in writable per-workspace Cargo cache under `--isolation fs`, and compact capability badges in plain `oxideswarm workers` — with zero wire-protocol or store-format changes.

## Context

Empirical stranger friction captured on `v0.4.10` during `DEMO-1` (`macOS` Apple M5, `test_runs/demo1_friction_mac_2026-12-15.md`) and `DEMO-4` (`Windows 11`, `test_runs/demo4_friction_win_2026-12-15.md`):

- **Read-only host `CARGO_HOME` blocks outside crates under `--isolation fs` (`F2` / `M2`, severity: `blocks`):** Both Windows AppContainer (`crates/worker/src/isolation/windows/`) and macOS Seatbelt (`crates/worker/src/isolation/macos.rs`) expose the host's `CARGO_HOME` read-only (`$CARGO_HOME/credentials.toml` denied) while leaving `CARGO_HOME` pointing at that host path. On `ripgrep 16.0.0` (`669cb4c7`), Windows failed with `Access is denied (os error 5)` and macOS returned `Operation not permitted (os error 1)` when probing writes to `$CARGO_HOME`. Passing `--env CARGO_HOME=.cargo-home` succeeded live under macOS Seatbelt (`6.53 s`, exit `0`), proving that a writable directory inside the workspace solves uncached downloads without weakening host isolation.
- **High command-line ceremony for the flagship path (`M1` / `M4`, severity: `confuses`):** Today a stranger must (a) inspect `oxideswarm workers --json` because plain `oxideswarm workers` (`crates/cli/src/cli_app/workers.rs`) omits `feat:workspaces`, `tool:cargo`, `os:*`, and `iso:*`, (b) invent a lowercase workspace name matching `validate_workspace_name` (`crates/core/src/task.rs`), (c) remember `--require-tool cargo --wait -- cargo test`, and (d) parse raw `Execution Time:` / `Workspace '...': sent ...` lines by eye to see cold-vs-warm speedup.
- **No wire change required:** `submit`, persistent workspaces ([design 0039](0039-agent-workspaces.md)), placement tags (`require:tool=cargo`, `require:os=*`, `require:iso=*`), and OS-level task isolation ([design 0033](0033-os-level-task-isolation.md)) already exist on `master` (`PROTOCOL_VERSION_CURRENT = 11` / `12`).

## Goals

- **G1.** Let a Rust developer run `oxideswarm test` from any repository root (a directory containing `Cargo.toml`) in one short command that picks a connected `tool:cargo` + `feat:workspaces` worker, derives a valid lowercase workspace name, syncs only changed files, executes `cargo test`, and prints a concise summary (worker, wall time, remote exec time, bytes synced).
- **G2.** Allow uncached outside Rust crates to build and pass `cargo test` under `--isolation fs` on macOS, Windows, and Linux without relaxing read-only protection on the worker host's `~/.cargo` (and without exposing host `$CARGO_HOME/credentials.toml`).
- **G3.** Show essential placement capabilities (`workspaces`, `cargo`, `iso:fs`, `os/arch`) in plain `oxideswarm workers` output so newcomers do not need `--json` just to check readiness.
- **G4.** Keep `0` wire-protocol changes, `0` new master state fields, and `0` changes to existing `oxideswarm submit` defaults.

## Non-goals

- Not a replacement for `oxideswarm submit`, `oxideswarm shard`, or `oxideswarm verify` ([design 0111](0111-team-plan-leases-and-verify-gate.md)).
- No automatic sharing of writable crate caches across different workspaces or untrusted tenants (each workspace keeps its own isolated cache directory inside its existing disk quota).
- No change to `v0.4.x` or `v0.5.0` scope: freeze `Q116` holds; this design targets `0.5.x` only after owner approval.

## Design

### D1. Thin client subcommand `oxideswarm test`

Add `oxideswarm test [OPTIONS] [-- <CARGO_TEST_ARGS>...]` in `crates/cli/src/cli_app/` as a pure client-side wrapper over the existing `submit --workspace` flow:

- **Defaults:**
  - Requires `Cargo.toml` in the working directory (or `--dir <PATH>`); fails fast with a clear message otherwise.
  - Derives `--workspace <NAME>` automatically as `test-<sanitized-dir>-<short-hash>` conforming strictly to `validate_workspace_name` (`[a-z0-9][a-z0-9._-]{0,63}`, never ending in `.`, never matching reserved Windows device names).
  - Sets `--require-tool cargo` and `--wait`.
  - Queries `ListWorkers` before uploading blobs: if no connected worker advertises both `feat:workspaces` and `tool:cargo`, exits non-zero immediately with the exact worker start command (`oxideswarm worker --workspaces`) instead of hanging in `Queued`.
- **Flags:** `--master`, `--workspace`, `--os`, `--worker`, `--isolation <off|fs>`, `--compare` (also runs local `cargo test` for wall-clock comparison), `--no-sync`, `--json`, and trailing `-- <extra cargo test args>`.
- **Output:** Streams `cargo test` stdout/stderr normally, then appends a 4-line footer (`Worker`, `Elapsed`, `Bytes synced`, plus `Local baseline` when `--compare` is set).

### D2. Writable per-workspace Cargo cache under `--isolation fs`

Keep host `CARGO_HOME` strictly read-only (and `$CARGO_HOME/credentials.toml` denied) in [design 0033](0033-os-level-task-isolation.md), while preventing Cargo from crashing on uncached crate downloads:

- Inside each persistent workspace (`<workspace_root>/<NAME>/`), the worker already creates `<workspace_root>/<NAME>/tree` and `<workspace_root>/<NAME>/tmp` (both writable inside the `--isolation fs` sandbox and accounted under `--workspace-max-mb`).
- When a workspace task executes with `--isolation fs` and the caller has **not** explicitly set `CARGO_HOME` in `--env`, the worker creates `<workspace_root>/<NAME>/cargo-home` (mode `0700` on Unix; AppContainer workspace-scoped ACL on Windows) and exports `CARGO_HOME=<workspace_root>/<NAME>/cargo-home` for the isolated child process while keeping host `$CARGO_HOME/bin` on `PATH` and read/exec-allowed in the sandbox profile (so `cargo` and `rustc` still execute cleanly, avoiding macOS `M3` `execvp` `EPERM`).
- **Offline / pre-warmed fast path:** If host `$CARGO_HOME/registry/cache` exists and `--offline` is passed (or the user sets `--env CARGO_HOME=<host>` explicitly? No: tasks cannot name host paths; instead, an optional read-only Cargo source replacement or worker flag `--workspace-cargo-home=isolated|host-ro`, defaulting to `isolated` on `--isolation fs` or `host-ro` when `--isolation fs+net`), `isolated` lets Cargo download missing crates into `<workspace_root>/<NAME>/cargo-home` (surviving across warm runs and bounded by the existing workspace quota, and deleted when the workspace is pruned), while `--isolation fs+net` has no network anyway and keeps read-only host cache lookup so `--offline` builds still reuse host-cached crates!
- **Decision point for owner (`Q-DEMO7-1`):** Should `--isolation fs` default to `<workspace>/cargo-home` (downloads work out of the box for any outside crate, at the cost of a one-time crates.io download per workspace) or keep read-only host `CARGO_HOME` by default and require a worker flag (`--writable-workspace-cargo-home`) / CLI flag? Recommendation: default to `<workspace>/cargo-home` under `--isolation fs` (since network is already permitted under `fs` and workspace disk quota already caps growth) while keeping read-only host `CARGO_HOME` under `--isolation fs+net` (where network is blocked and `--offline` relies on host cache).

### D3. Compact capability summary in plain `oxideswarm workers`

Add a compact `CAPABILITIES` / `TAGS` column or bracketed suffix to plain `oxideswarm workers` (matching the tabular layout `oxideswarm doctor` already renders!) showing `os/arch`, `iso:<level>`, `workspaces` (when `feat:workspaces` is present), and detected tools (`tool:cargo`, `tool:rustc`, `tool:git`) so newcomers can verify readiness without `--json`.

## Compatibility

- **Wire protocol:** Unchanged (`0` new message variants, `0` struct field changes, `0` extension changes). Works against any `0.4.9+` / `0.5.x` master and worker.
- **Mixed versions:** A `0.5.x` CLI running `oxideswarm test` works immediately against a `0.4.11` or `0.5.0` master and worker. D2 applies locally on upgraded workers with no master change.

## Security

- **Host `CARGO_HOME` isolation preserved:** Under D2, a sandboxed task can never write to, tamper with, or poison the worker host's `~/.cargo` registry, `bin/`, or `config.toml`, and host `$CARGO_HOME/credentials.toml` remains completely inaccessible.
- **Quota & cleanup:** `<workspace_root>/<NAME>/cargo-home` sits inside the workspace directory, so `WorkspaceStore` disk-budget enforcement (`--workspace-max-mb`) and workspace eviction/removal reclaim it automatically; `WorkspaceGuard::sync` never touches sibling `cargo-home/` outside `tree/`.
- **Input validation:** `oxideswarm test` reuses `validate_workspace_name` and `Placement` validation; no secrets, master tickets, or host paths are echoed in the summary footer.
- **macOS Seatbelt binary exec (`M3`):** Seatbelt explicitly grants read/exec to the resolved `cargo`/`rustc` binary directories independent of the task's `CARGO_HOME` env var.

## Test plan

- **Unit tests (`crates/cli`):** `oxideswarm test` workspace-name sanitization (uppercase, dots, Unicode, >64 chars, Windows reserved names), argv forwarding (`--os`, `--worker`, `--isolation`, `--`), and fail-fast check when no `feat:workspaces` + `tool:cargo` worker is connected.
- **Worker isolation tests (`crates/worker`):** Verify under macOS Seatbelt and Windows AppContainer (`--isolation fs`) that a task writing to `$CARGO_HOME` writes inside `<workspace>/cargo-home` (and cannot write to host `~/.cargo`), while `cargo --version` still executes cleanly (`M3`), and `--isolation fs+net` keeps read-only host cache accessible for `--offline`.
- **Live two-machine test:** Run `oxideswarm test --compare` from macOS against a Windows `--isolation fs` worker on an uncached outside crate (`ripgrep 16.0.0`), verifying cold download + build succeeds without manual `--env CARGO_HOME=...` and warm re-run sends `0 B`.

## Work items

*(Proposed only — not added to `docs/BACKLOG.md` until owner approves after `0.5.0`.)*

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| `DEMO-7a` | Client `oxideswarm test` wrapper | `crates/cli/src/cli_app.rs`, `crates/cli/src/cli_app/test_cmd.rs` | Single command runs remote `cargo test` with fail-fast worker check and 4-line summary | Proposed |
| `DEMO-7b` | Isolated per-workspace `CARGO_HOME` under `--isolation fs` | `crates/worker/src/workspace.rs`, `crates/worker/src/isolation/{macos,windows,linux}.rs`, `crates/worker/src/runner/supervise.rs` | Outside crate downloads and passes under `--isolation fs` on macOS/Windows/Linux without writing host `~/.cargo` | Proposed |
| `DEMO-7c` | Capability badges in plain `oxideswarm workers` | `crates/cli/src/cli_app/workers.rs` | Plain `oxideswarm workers` shows `os/arch`, `iso`, `workspaces`, and `tool:*` | Proposed |

## Status log

- `2026-12-15`: Drafted (`DEMO-7`, claimed design `0124`) from empirical `DEMO-1` (`macOS`) and `DEMO-4` (`Windows 11`) stranger friction logs. Status `Proposed`; awaits owner decision after `0.5.0`.
