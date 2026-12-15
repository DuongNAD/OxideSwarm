# Demo: offload `cargo test` to a second machine

Run `cargo test` from any Rust repository on another machine in your OxideSwarm
grid twice — once cold (syncing files and building `target/` remotely) and once
warm (reusing remote `target/` with zero unchanged blobs re-uploaded) — then
print a 5-line timing and sync summary.

## Prerequisites

1. `oxideswarm` installed on both machines ([README.md](../../README.md#install)).
2. A running cluster with a worker that has `cargo` (`tool:cargo`) and
   `--workspaces` enabled (see [offload-cargo-test.md](../../docs/guides/offload-cargo-test.md)).

## Run

From the root of any Rust repository (one with `Cargo.toml`):

```bash
# macOS / Linux (uses saved config or OXIDESWARM_MASTER)
bash examples/demo-cargo-test/run.sh --compare -- -p rusty_grid_core --lib

# Pin a remote Windows worker with filesystem isolation
bash examples/demo-cargo-test/run.sh --os windows --isolation fs --compare
```

## Options

| Flag | Default | Purpose |
|---|---|---|
| `--master <ADDR\|TICKET>` | Saved config / `OXIDESWARM_MASTER` | Master address or P2P ticket (never printed in summary) |
| `--workspace <NAME>` | `demo-<dirname>` | Remote workspace name |
| `--compare` | Off | Also run the same `cargo test` locally as a baseline |
| `--isolation <off\|fs>` | Unset | Forward `--require-isolation <LEVEL>` |
| `--os <macos\|windows\|linux>` | Unset | Forward `--require-os <OS>` |
| `--worker <NAME>` | Unset | Pin a specific remote worker (`--worker`) |
| `-- <ARGS...>` | *(none)* | Extra arguments passed to `cargo test` |

No new CLI commands are needed: the script only invokes `oxideswarm doctor` and
`oxideswarm submit --workspace ... --require-tool cargo --wait -- cargo test`.
