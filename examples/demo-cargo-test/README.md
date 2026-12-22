# Demo: offload `cargo test` to a second machine

Run `cargo test` for any Rust project on another grid machine twice (cold, then
warm with the remote `target/`) and print a 5-line timing and sync summary.
You need `oxideswarm` on both machines and a worker with `tool:cargo` and
`--workspaces` ([guide](../../docs/guides/offload-cargo-test.md)).

## Run

Clone the repository (the scripts are not in the release archives), then run from
your project's root. `--env` is for a macOS or Linux worker; for dependencies on
any worker see [this section](../../docs/guides/offload-cargo-test.md#dependencies-under---isolation-fs).

```bash
git clone --depth 1 https://github.com/DuongNAD/OxideSwarm.git "$HOME/OxideSwarm"
cd /path/to/your-rust-project
bash "$HOME/OxideSwarm/examples/demo-cargo-test/run.sh" --env CARGO_HOME=.cargo-home --compare
# Windows PowerShell (same options):
powershell -ExecutionPolicy Bypass -File "$HOME\OxideSwarm\examples\demo-cargo-test\run.ps1" --compare
```

## Options

| Flag | Default | Purpose |
|---|---|---|
| `--master <ADDR\|TICKET>` | Saved config / `OXIDESWARM_MASTER` | Master address or P2P ticket (never printed in summary) |
| `--workspace <NAME>` | `demo-<dirname>` | Remote workspace name |
| `--compare` | Off | Also run the same `cargo test` locally as a baseline |
| `--isolation <off\|fs>` | Unset | `fs` forwards `--require-isolation fs` (with `--os macos\|linux` it also sets `CARGO_HOME=.cargo-home`) |
| `--os <macos\|windows\|linux>` | Unset | Forward `--os <OS>` |
| `--worker <NAME>` | Unset | Pin a specific remote worker |
| `--env <KEY=VAL>` | Unset | Environment variable for the remote task (repeatable) |
| `--bin <PATH>` | `OXIDESWARM_BIN` or `PATH` | Path to the `oxideswarm` binary |
| `-- <ARGS...>` | *(none)* | Extra arguments passed to `cargo test` |
