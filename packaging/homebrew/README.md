# OxideSwarm Homebrew Formula (`ECO-5`)

This directory holds the Homebrew formula for installing prebuilt OxideSwarm release binaries (`oxideswarm`, `rusty-grid`, `ox-mode`) from verified GitHub release archives on macOS (Apple Silicon and Intel) and Linux (`x86_64`).

## Install

From a checkout of this repository:

```bash
brew install --formula packaging/homebrew/Formula/oxideswarm.rb
```

If this directory is published as a Homebrew tap (`Formula/oxideswarm.rb`):

```bash
brew tap DuongNAD/oxideswarm
brew install DuongNAD/oxideswarm/oxideswarm
```

## Verify and Configure Secrets

```bash
oxideswarm --version
rusty-grid --version
ox-mode --version
```

No `cluster.secret` or identity key is ever included in the package. On a master machine, create a secret before starting:

```bash
oxideswarm secret generate
chmod 600 ~/.oxideswarm/cluster.secret
```

On a worker machine, copy `~/.oxideswarm/cluster.secret` from the master (mode `0600`), pass `--secret-file <PATH>`, or set `OXIDESWARM_SECRET_FILE=<PATH>`, then verify connectivity:

```bash
oxideswarm doctor --master <MASTER_IP>:8088
```

## Current Limits

- **Unsigned binaries:** GitHub release archives are attested with SLSA build provenance (`SHA256SUMS` + `gh attestation verify`), while Apple code signing / notarization remains an open owner step in `ECO-5`.
- **Standard build only:** This formula installs the default CPU archives (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`). Workers needing `gpu-wgpu` hardware detection should use the `-gpu` release archive or [the user-local installer](../../scripts/install.sh) with `--gpu`.

## Updating Checksums for a New Release

After a tagged release publishes `SHA256SUMS`:

```bash
gh release download v<VERSION> -p SHA256SUMS
python3 scripts/update_packaging_checksums.py --version <VERSION> --sums SHA256SUMS
ruby -c packaging/homebrew/Formula/oxideswarm.rb
```
