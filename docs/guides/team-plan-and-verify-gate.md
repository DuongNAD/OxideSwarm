# Coordinate coding agents with a shared plan, git leases, and the verify gate

## Goal

Multiple coding agents share one `.oxideswarm/plan.toml`, claim conflict-free task leases as git refs (`refs/oxideswarm/lease/<task-id>`), enforce `owned_paths` with `oxideswarm plan check-diff`, run fail-closed verification across isolated grid workers with `oxideswarm verify`, render a freshness-checked PR body with `oxideswarm plan pr-body --require-fresh`, and unblock dependent tasks with `oxideswarm plan done` ([design 0111](../design/0111-team-plan-leases-and-verify-gate.md)).

## Prerequisites

- The `oxideswarm` CLI (`cargo build --release --bin oxideswarm`) and Git on every agent machine.
- A Git remote (`origin`) that every agent can push branches and `refs/oxideswarm/lease/*` refs to.
- A running OxideSwarm master and at least one connected worker started with `--workspaces --isolation fs` and authentication enabled ([two-machine-cluster.md](two-machine-cluster.md), [offload-cargo-test.md](offload-cargo-test.md)). On Windows `--isolation fs` workers running a user-profile Python install, pass `--isolation-read-dir <PYTHON_DIR>` and keep `--workspace-root` inside a dedicated OxideSwarm subdirectory such as `%USERPROFILE%\.oxideswarm\workspaces`.
- Full CLI and MCP tool flags (`plan_snapshot`, `task_claim`, `task_renew`, `task_release`, `verify`): [docs/reference.md](../reference.md) and [mcp-client-setup.md](mcp-client-setup.md).

## Steps

### 1. Commit `.oxideswarm/plan.toml` on the base branch

`oxideswarm plan status`, `plan claim`, and `verify` load `.oxideswarm/plan.toml` from the committed base branch (`[project].base`, such as `main` or `master`) so an unreviewed task branch cannot weaken its own `owned_paths` or verification profiles (`plan_source: "base"`).

On an agent or maintainer machine, add `.oxideswarm/plan.toml` (`crates/cli/src/plan.rs`) with `[project]`, one or more `[profile.<name>]` blocks, and `[[task]]` entries:

```toml
[project]
base = "main"

[profile.unit]
command = ["python", "-m", "unittest", "discover", "-s", "tests", "-v"]
require = ["iso:fs", "tool:python"]

[[task]]
id = "WAVE-1"
title = "Add clamp helper and unit tests"
status = "open"
owned_paths = ["src/math_ops.py", "tests/test_math.py"]
verify = ["unit"]

[[task]]
id = "WAVE-2"
title = "Add stats summary using clamp"
status = "open"
depends_on = ["WAVE-1"]
owned_paths = ["src/stats.py", "tests/test_stats.py"]
verify = ["unit"]
```

Commit and push `.oxideswarm/plan.toml` to `origin/main`, then validate the file and print the compact (at most 30 lines) wave snapshot.

On the agent machine (macOS or Linux):

```bash
oxideswarm plan check
oxideswarm plan status
```

On the agent machine (Windows PowerShell):

```powershell
oxideswarm.exe plan check
oxideswarm.exe plan status
```

Expected output:

```text
plan check OK: 2 task(s), 1 profile(s) (.oxideswarm/plan.toml)
base main@<BASE_SHA>
WAVE-1  open     Add clamp helper and unit tests
WAVE-2  open     needs WAVE-1
recent merges: <BASE_SHA> chore: seed demo-service with team plan
```

### 2. Claim a task lease and isolated worktree

`oxideswarm plan claim` pushes a compare-and-swap lease commit to `refs/oxideswarm/lease/<TASK_ID>` on `origin` (default TTL 45 minutes, max 1440) and creates a dedicated worktree `wt-<TASK_ID>` on branch `team/<TASK_ID>`. If a second agent tries to claim the same task while the lease is active, the push fails immediately without touching the remote ref.

On Agent A's machine (macOS, Linux, or Windows PowerShell):

```bash
oxideswarm plan claim WAVE-1 --holder agent-a
```

To extend an active lease while work is still in progress:

On Agent A's machine:

```bash
oxideswarm plan renew WAVE-1 --holder agent-a --ttl-minutes 60
```

If another agent (`agent-b`) attempts `oxideswarm plan claim WAVE-1 --holder agent-b` before expiry, the CLI exits with status `1` and reports `error: task 'WAVE-1' already has an active lease held by 'agent-a' until <TIMESTAMP>`.

### 3. Implement inside the worktree and enforce `owned_paths`

Make commits only inside `wt-WAVE-1` (`team/WAVE-1`). Before opening a PR or calling `verify`, confirm that every changed path lies inside `WAVE-1`'s `owned_paths`:

On Agent A's machine (inside `wt-WAVE-1`):

```bash
oxideswarm plan check-diff origin/main..HEAD
```

- If a commit touches an unowned file (for example `README.md`), `check-diff` exits `1` and prints `error: path 'README.md' is outside owned_paths of task 'WAVE-1'`.
- When all changed files match `owned_paths`, `check-diff` exits `0` and prints `plan check-diff OK: 2 file(s) in 'origin/main..HEAD' all within owned_paths of WAVE-1`.

### 4. Run the verification gate across the grid

`oxideswarm verify` syncs the worktree into a remote worker workspace, executes every profile named in `task.verify` (respecting `require`, `matrix`, and `shards`), records `.oxideswarm/verify/<TASK_ID>.json` (including the verified `base` commit), and emits a compact JSON report capped at 4 KiB (`--json`) so an MCP or CLI coding agent does not overflow its context window. `--timeout-secs` sets the per-task execution timeout for each cell (default `1800`), while `--wait-secs` (MCP `wait_secs`) bounds the whole run including uploads and defaults to `placeable_cells * timeout_secs + 5` so queued profiles behind limited worker slots do not time out at a single task's timeout. After three consecutive identical failures on the same task, the circuit breaker marks the lease blocked until a human runs `oxideswarm plan unblock <TASK_ID> --by <PERSON>`.

On Agent A's machine (inside `wt-WAVE-1`, macOS or Linux):

```bash
oxideswarm verify \
  --task WAVE-1 \
  --agent agent-a \
  --master <MASTER_IP>:<MASTER_PORT> \
  --json
```

On Agent A's machine (inside `wt-WAVE-1`, Windows PowerShell):

```powershell
oxideswarm.exe verify `
  --task WAVE-1 `
  --agent agent-a `
  --master <MASTER_IP>:<MASTER_PORT> `
  --json
```

### 5. Render a freshness-checked PR body

`oxideswarm plan pr-body --require-fresh` reads `.oxideswarm/plan.toml` and `.oxideswarm/verify/WAVE-1.json`, verifies that the recorded `base` commit still matches the tip of `origin/main` (exiting non-zero if `main` has moved on), and prints a Markdown pull request body with the full per-profile verification table.

On Agent A's machine (inside `wt-WAVE-1`):

```bash
oxideswarm plan pr-body \
  --task WAVE-1 \
  --require-fresh \
  --summary "Add clamp helper and unit tests"
```

Push `team/WAVE-1` and open a pull request with that body for human review and merge.

### 6. Mark the merged task done and unblock downstream tasks

After `team/WAVE-1` merges into `main`, run `oxideswarm plan done WAVE-1` on the base checkout. It rewrites `WAVE-1`'s status from `open` to `done` in `.oxideswarm/plan.toml` and deletes `refs/oxideswarm/lease/WAVE-1` on `origin`. Commit and push the updated `.oxideswarm/plan.toml` to `main` so every agent's base-branch snapshot unblocks `WAVE-2`.

On the maintainer machine (base checkout on `main`):

```bash
git pull origin main
oxideswarm plan done WAVE-1
git add .oxideswarm/plan.toml
git commit -m "chore(plan): mark WAVE-1 done"
git push origin main
oxideswarm plan status
```

To give up a claimed task without completing it, delete the lease ref with `oxideswarm plan release <TASK_ID> --holder <AGENT_ID>`.

## Verify

On Agent A's machine (inside `wt-WAVE-1`), confirm that `oxideswarm verify --json` exits `0` with `"ok": true` and `"plan_source": "base"`, and that `oxideswarm plan pr-body --task WAVE-1 --require-fresh` exits `0`.

Expected `oxideswarm verify --json` output:

```json
{"task":"WAVE-1","commit":"<HEAD_SHA>","ok":true,"untrusted_data":true,"cells":[{"profile":"unit","os":"windows","arch":"x86_64","worker":"team-win-iso","worker_id":"<WORKER_UUID>","link":"tcp","toolchain":"x86_64-windows","exit":0,"secs":12.0,"task_id":"<TASK_UUID>"}],"omitted":0,"partial":false,"plan_source":"base","base":"<BASE_SHA>"}
```

Expected `oxideswarm plan status` after merging `WAVE-1` and pushing the `plan done` update:

```text
base main@<NEW_MAIN_SHA>
WAVE-2  open     Add stats summary using clamp
WAVE-1  done     Add clamp helper and unit tests
recent merges: <NEW_MAIN_SHA> chore(plan): mark WAVE-1 done, <WAVE1_SHA> feat: add clamp helper and tests, <BASE_SHA> chore: seed demo-service with team plan
```

### Recorded run

Run on `2026-12-05` (`00:08 UTC`) on a Windows 11 Pro `x86_64` workstation (`20` logical CPU cores, `48 GB` RAM) using an isolated loopback cluster (ephemeral TCP port via `--port-file`, `--dashboard-port 0`, `--discovery-port 0`, generated `cluster.secret`, no `--insecure`, isolated bare Git remote) built from `origin/master` commit `688ecfeb` (`rusty-grid 0.4.7`):

| Field | Value |
|---|---|
| Host hardware and OS | Desktop workstation, 20 logical CPU cores, 48 GB RAM, Windows 11 Pro `x86_64` |
| Release / binary | `rusty-grid 0.4.7` (`688ecfeb`, release build) |
| Worker | `team-win-iso` (`--isolation fs --workspaces --max-concurrency 2 --no-gpu --no-portal`, dedicated `.oxideswarm/workspaces`, `--isolation-read-dir <PYTHON_DIR>`) |

| Step | Command focus | Exit | Wall clock | Observed result |
|---|---|---|---|---|
| Plan validation | `oxideswarm plan check` | `0` | `0.073 s` | `plan check OK: 2 task(s), 1 profile(s)` |
| Initial snapshot | `oxideswarm plan status` | `0` | `0.283 s` | `WAVE-1 open`, `WAVE-2 open needs WAVE-1` |
| Lease claim (Agent A) | `oxideswarm plan claim WAVE-1 --holder agent-a` | `0` | `0.801 s` | Created `refs/oxideswarm/lease/WAVE-1` + `wt-WAVE-1` (`team/WAVE-1`) |
| Lease contention (Agent B) | `oxideswarm plan claim WAVE-1 --holder agent-b --no-worktree` | `1` | `0.561 s` | Refused: `already has an active lease held by 'agent-a'` |
| Lease renewal | `oxideswarm plan renew WAVE-1 --holder agent-a --ttl-minutes 60` | `0` | `0.467 s` | Fast-forward lease update (`710b1a8f -> c573e469`) |
| Out-of-scope check | `oxideswarm plan check-diff origin/main..HEAD` (`README.md`) | `1` | `0.232 s` | `path 'README.md' is outside owned_paths of task 'WAVE-1'` |
| In-scope check | `oxideswarm plan check-diff origin/main..HEAD` (`src/math_ops.py`, `tests/test_math.py`) | `0` | `0.262 s` | `plan check-diff OK: 2 file(s) ... all within owned_paths of WAVE-1` |
| Grid verify (cold) | `oxideswarm verify --task WAVE-1 --agent agent-a --json` | `0` | `13.125 s` | `392 B` compact JSON (`ok: true`, `plan_source: "base"`, `base` persisted); wrote `557 B` `.oxideswarm/verify/WAVE-1.json` |
| Grid verify (warm) | `oxideswarm verify --task WAVE-1 --agent agent-a --json` | `0` | `13.669 s` | `ok: true` (`exit 0`, worker `12.6 s`) |
| Fresh PR body | `oxideswarm plan pr-body --task WAVE-1 --require-fresh` | `0` | `0.154 s` | Rendered Markdown PR table matching `base` commit `1cf527b65db9` |
| Complete & unblock | `oxideswarm plan done WAVE-1` + commit/push + `plan status` | `0` | `0.708 s` / `0.258 s` | `lease_deleted=true`, `unblocked=[WAVE-2]`; `WAVE-2 open` |
| Downstream claim + release | `plan claim WAVE-2` + `plan release WAVE-2` | `0` / `0` | `0.846 s` / `0.361 s` | Claimed and cleanly deleted `refs/oxideswarm/lease/WAVE-2` |

After stopping the worker, `windows\revoke-isolation-acls.ps1 -ManifestPath <LOG> -RemoveManifest` cleanly revoked all temporary `oxideswarm.toolchain` capability SIDs.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `unknown field ... expected 'base' or 'contracts'` in `plan check` | `.oxideswarm/plan.toml` uses `[verify.*]` or `[[tasks]]` instead of `[profile.*]` and `[[task]]`, or adds unsupported keys (`#[serde(deny_unknown_fields)]`) | Match the exact schema in Step 1 (`[project].base`, `[profile.<name>].command`/`require`, `[[task]]` with `status = "open"\|"review"\|"done"\|"dropped"`). |
| `cannot claim task 'WAVE-2': dependency 'WAVE-1' has status 'open'` even after `plan done WAVE-1` | `oxideswarm plan done` updated `.oxideswarm/plan.toml` locally, but the change was not yet committed and pushed to `origin/<base>` | Commit and push `.oxideswarm/plan.toml` to the base branch (Step 6); `plan status` and `plan claim` read the committed base plan by design. |
| `refusing to rewrite the DACL of user folder '...' as workspace_root` on Windows `--isolation fs --workspaces` | `--workspace-root` points directly at a generic user directory instead of a dedicated OxideSwarm folder | Point `--workspace-root` at a dedicated OxideSwarm subdirectory such as `%USERPROFILE%\.oxideswarm\workspaces` (or leave the default). |
| `oxideswarm plan pr-body --require-fresh` exits non-zero (`stale`) | The base branch (`origin/main`) advanced after `.oxideswarm/verify/<TASK_ID>.json` was recorded | Rebase or merge `origin/main` into the task branch and re-run `oxideswarm verify --task <TASK_ID>` before rendering the PR body. |
| `oxideswarm verify` refuses with a circuit-breaker block | The same task failed three consecutive times with the same failure signature | Have a human inspect the failure, fix or adjust the task, and run `oxideswarm plan unblock <TASK_ID> --by <PERSON>` before retrying. |
| First Windows `--isolation fs` worker start takes ~20 s with `--isolation-read-dir <PYTHON_DIR>` | The worker grants the `oxideswarm.toolchain` capability SID recursively over the Python directory on first startup | Wait for registration to complete once; subsequent starts skip unchanged grants, and `windows\revoke-isolation-acls.ps1` removes grants on cleanup. |
