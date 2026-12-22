# Demo: offload `cargo test` to a second machine

Run `cargo test` from any Rust repository on another grid machine
twice (cold sync and build, then warm reuse of remote `target/`) and print a
5-line timing and sync summary.

## Prerequisites

1. `oxideswarm` installed on both machines ([README.md](../../README.md#install)).
2. A running cluster with a worker that has `cargo` (`tool:cargo`) and
   `--workspaces` enabled (see [offload-cargo-test.md](../../docs/guides/offload-cargo-test.md)).

## Run

The scripts are in the repository, not in the release archives or installers.
Clone it once, then run the script from the root of the Rust project you want to
test (the directory with `Cargo.toml`).

macOS, Linux, or Git Bash:

```bash
git clone --depth 1 https://github.com/DuongNAD/OxideSwarm.git "$HOME/OxideSwarm"
cd /path/to/your-rust-project
# Saved config or OXIDESWARM_MASTER names the master; --env is for a macOS or Linux worker
bash "$HOME/OxideSwarm/examples/demo-cargo-test/run.sh" --env CARGO_HOME=.cargo-home --compare

# Pin a Windows worker with filesystem isolation (no CARGO_HOME override)
bash "$HOME/OxideSwarm/examples/demo-cargo-test/run.sh" --os windows --isolation fs --compare
```

Windows PowerShell:

```powershell
git clone --depth 1 https://github.com/DuongNAD/OxideSwarm.git "$HOME\OxideSwarm"
cd C:\path\to\your-rust-project
powershell -ExecutionPolicy Bypass -File "$HOME\OxideSwarm\examples\demo-cargo-test\run.ps1" --compare
```

`run.ps1` takes the same options as `run.sh`, also spelled `-Master`,
`-Workspace`, `-Compare`, `-Isolation`, `-Os`, `-Worker`, `-Env` and `-Bin`.

A worker with `--isolation fs` that has not downloaded the project's dependencies
needs the steps in
[Dependencies under `--isolation fs`](../../docs/guides/offload-cargo-test.md#dependencies-under---isolation-fs).

## Options

| Flag | Default | Purpose |
|---|---|---|
| `--master <ADDR\|TICKET>` | Saved config / `OXIDESWARM_MASTER` | Master address or P2P ticket (never printed in summary) |
| `--workspace <NAME>` | `demo-<dirname>` | Remote workspace name |
| `--compare` | Off | Also run the same `cargo test` locally as a baseline |
| `--isolation <off\|fs>` | Unset | Forward `--require-isolation fs` (`off` adds nothing; sets `CARGO_HOME=.cargo-home` for `--os macos\|linux`) |
| `--os <macos\|windows\|linux>` | Unset | Forward `--os <OS>` |
| `--worker <NAME>` | Unset | Pin a specific remote worker (`--worker`) |
| `--env <KEY=VAL>` | Unset | Pass an environment variable to the remote task (repeatable) |
| `--bin <PATH>` | `OXIDESWARM_BIN` or `PATH` | Path to the `oxideswarm` binary |
| `-- <ARGS...>` | *(none)* | Extra arguments passed to `cargo test` |

No new CLI commands are needed: the script only invokes `oxideswarm doctor` and
`oxideswarm submit --workspace ... --require-tool cargo --wait -- cargo test`.
