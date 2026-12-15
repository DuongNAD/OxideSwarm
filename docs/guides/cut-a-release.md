# Cut a release

## Goal

Build, tag, verify, and publish a versioned OxideSwarm release for Linux, macOS, and Windows from a clean `master` merge commit, with verified `SHA256SUMS`, GitHub provenance attestations, and passing macOS and Windows smoke checks.

## Prerequisites

- Maintainer access on [DuongNAD/OxideSwarm](https://github.com/DuongNAD/OxideSwarm). Today only the owner holds merge rights to protected `master` and tag-push rights (`LV-15`; see [Accounts and secrets](#accounts-and-secrets)).
- Git, GitHub CLI (`gh`, authenticated with `repo` and `workflow` scope), `python3` (on Windows, invoke Python as `python` or `py -3`), OpenSSL `3.x` (on macOS, stock `/usr/bin/openssl` is LibreSSL and lacks `ED25519`, so install `brew install openssl@3` and put its `bin` directory first on `PATH`; on Windows, run `openssl version` first and prepend Git for Windows OpenSSL `3.x`, typically `C:\Program Files\Git\usr\bin`, to `$env:PATH` whenever `openssl` is missing or older than `3.x`), and the Rust toolchain used by CI (`1.96.0` in [.github/workflows/ci.yml](../../.github/workflows/ci.yml); `rust-version` in [Cargo.toml](../../Cargo.toml) is the MSRV).
- For archive checks: `shasum` (`macOS`) or `sha256sum` (`Linux`), and PowerShell (`Get-FileHash`, `Expand-Archive`) on `Windows`.
- A test machine on macOS (`aarch64-apple-darwin` or `x86_64-apple-darwin`) and a test machine on Windows (`x86_64-pc-windows-msvc`) to run the release smoke checks.
- An isolated temporary directory on each test machine so checks never touch an existing cluster, `~/.oxideswarm`, or ports `8088` and `8080`.

## Steps

> On Windows, run the `bash` blocks below in **Git Bash** (bundled with Git for Windows), or use PowerShell 5.1 equivalents (`Push-Location fuzz; cargo metadata --format-version 1 | Out-Null; Pop-Location`, `Get-FileHash`, `Select-Object -First 30`), guarding native commands (`git`, `gh`, `python`, `openssl`) with `if ($LASTEXITCODE -ne 0) { throw "..." }` because `$ErrorActionPreference = 'Stop'` alone does not fail on non-zero native exit codes.

### 1. Check the wire version and release-train rule

Compare `origin/master` against the previous release tag `v<PREV>` to see whether any merged change touched [crates/core/src/protocol.rs](../../crates/core/src/protocol.rs) (`PROTOCOL_VERSION_CURRENT`, `PROTOCOL_VERSION_MIN_COMPATIBLE`) or [crates/master/src/store.rs](../../crates/master/src/store.rs) (`STORE_FORMAT_VERSION`):

- **No wire change (`0.4.x` patch releases):** the two protocol constants and `STORE_FORMAT_VERSION` are unchanged since `v<PREV>` (when the one-version window is open `PROTOCOL_VERSION_MIN_COMPATIBLE == PROTOCOL_VERSION_CURRENT - 1`; when closed `PROTOCOL_VERSION_MIN_COMPATIBLE == PROTOCOL_VERSION_CURRENT`, [design 0083](../design/0083-one-version-window.md) D1). Note `"no wire change"` in the pull request and changelog.
- **Wire change:** the wire-change pull request itself bumps `PROTOCOL_VERSION_CURRENT` and states `"wire change"` in its description; if the change cannot be carried across the window, that pull request sets `PROTOCOL_VERSION_MIN_COMPATIBLE = PROTOCOL_VERSION_CURRENT`, states `"wire change, window closed"`, and deletes `crates/core/tests/data/wire_layout_previous.txt` (which exists only while `MIN < CURRENT`, with its `# protocol_version` header equal to `MIN`, [design 0083](../design/0083-one-version-window.md) D1 and D7). A release pull request never edits those constants. Cut the release within 48 hours of the wire-change merge, or before the next wire change merges, whichever comes first ([design 0076](../design/0076-protocol-compatibility-and-release-train.md) D1.2).

On the release author's workstation:

```bash
git fetch origin --tags
# Empty output means no wire change (`|| true` prevents exit 1 under `set -e`):
git diff v<PREV> origin/master -- crates/core/src/protocol.rs crates/master/src/store.rs | grep -E '^[-+].*(PROTOCOL_VERSION_(CURRENT|MIN_COMPATIBLE)|STORE_FORMAT_VERSION)' || true
grep -n -E "PROTOCOL_VERSION_(CURRENT|MIN_COMPATIBLE)" crates/core/src/protocol.rs
grep -n "STORE_FORMAT_VERSION" crates/master/src/store.rs
```

PowerShell 5.1 equivalent:

```powershell
git fetch origin --tags
git diff v<PREV> origin/master -- crates/core/src/protocol.rs crates/master/src/store.rs | Select-String -Pattern '^[-+].*(PROTOCOL_VERSION_(CURRENT|MIN_COMPATIBLE)|STORE_FORMAT_VERSION)'
Select-String -Path crates/core/src/protocol.rs -Pattern 'PROTOCOL_VERSION_(CURRENT|MIN_COMPATIBLE)'
Select-String -Path crates/master/src/store.rs -Pattern 'STORE_FORMAT_VERSION'
```

### 2. Get the owner's go-ahead and prepare the release pull request

1. Ask the owner for explicit approval to cut `<X.Y.Z>` and record the date and exact quote (`"<OWNER_APPROVAL>"`) for the pull request description (matching pull requests `321` and `339`).
2. Create `<AUTHOR>/release-<X.Y.Z>` from `origin/master` and update the release files:
   - [Cargo.toml](../../Cargo.toml): set `[workspace.package] version = "<X.Y.Z>"`. Workspace crates inherit `version.workspace = true`; keep `version = "0.0.0"` in `fuzz/Cargo.toml`.
   - [CITATION.cff](../../CITATION.cff): set `version` to `"<X.Y.Z>"` and `date-released` to the release date (`s5b_release_readiness_m2_citation_and_skew_pin_e2e` compares it with `Cargo.toml`).
   - [scripts/install.sh](../../scripts/install.sh) and [scripts/install.ps1](../../scripts/install.ps1): set the default version (`DEFAULT_VERSION`, `$DefaultVersion`, and the `(default: ...)` help text) to `<X.Y.Z>`; keep CRLF line endings in `install.ps1`.
   - [Cargo.lock](../../Cargo.lock) and [fuzz/Cargo.lock](../../fuzz/Cargo.lock): refresh the OxideSwarm workspace package version entries and confirm `cargo check --workspace --all-targets --locked` passes.
   - [CHANGELOG.md](../../CHANGELOG.md): move the items under `## [Unreleased]` into `## [<X.Y.Z>] - <YYYY-MM-DD>`, write a summary paragraph naming protocol and store compatibility, and add `### Upgrading from <PREV>`. Leave an empty `## [Unreleased]` section at the top.
   - [README.md](../../README.md): update all `v<PREV>` / `<PREV>` installer, archive, and `xattr` references in `Install` (verify with `git grep "<PREV>" README.md`).
   - [docs/reference.md](../reference.md): update all `v<PREV>` / `<PREV>` installer defaults (`--version`), archive, `sudo install`, Windows `Path`, and `xattr` references in `Install`, plus `OxideSwarm <X.Y.Z> covers the user story above` in `Status and limits` (verify with `git grep "<PREV>" docs/reference.md`).
   - [packaging/usb/README.md](../../packaging/usb/README.md): update the `make_kit.sh ... --version <PREV>` example commands to `<X.Y.Z>` (keep historical `0.4.10+` signing-boundary notes intact).
   - [DEPLOYMENT.md](../../DEPLOYMENT.md): update the protocol release range line in section `3.5`.
   - [ROADMAP.md](../ROADMAP.md): update `- Releases (<YYYY-MM-DD>):` under `## Today`, the release summary paragraph under `## Where the project stands`, and add a row to the `Releases` table (no status-log entry).
   - [BACKLOG.md](../BACKLOG.md): append one dated line `Release <X.Y.Z> prepared (<wire and contents summary>)` to `## Status log` (or note explicitly in the pull request if `BACKLOG.md` is updated in a separate docs PR; whenever `BACKLOG.md` is edited, run the `backlog` test below).

On the release author's workstation:

```bash
git switch -c <AUTHOR>/release-<X.Y.Z> origin/master
# After editing Cargo.toml, refresh the workspace entries in Cargo.lock and fuzz/Cargo.lock:
cargo metadata --format-version 1 > /dev/null
(cd fuzz && cargo metadata --format-version 1 > /dev/null)
cargo check --workspace --all-targets --locked
python3 tests/test_m1_challenger_hygiene.py
cargo test --locked -p rusty_grid_cli --test e2e_opaque_suite s5b_release_readiness_m2_citation_and_skew_pin_e2e
# If docs/BACKLOG.md item statuses changed, also verify the recount gate:
# cargo test --locked -p rusty_grid_cli --test e2e_opaque_suite backlog
```

3. Commit the release preparation commit on `<AUTHOR>/release-<X.Y.Z>`, push it, and open the pull request quoting the owner's approval, protocol/store compatibility (`mixes freely with <PREV>`), changed files, contents, and post-merge tag/smoke steps (modeled on pull requests `321` and `339`). Because `.github/workflows/release.yml` triggers on pull requests touching `Cargo.toml` and `Cargo.lock` (building the Linux and Windows targets as workflow artifacts on pull requests after `CI-2` / `#540`, and all eight targets including macOS on pushes to `master` and `v*` tags, writing `SHA256SUMS` and running `actions/attest` without creating a release), wait for both `ci required` and the `Release` workflow checks to pass. Run `gh workflow run release.yml --ref <AUTHOR>/release-<X.Y.Z> -f mode=attest-only` only when testing changes to `.github/workflows/release.yml` itself (which exercises all eight targets including macOS).

On the release author's workstation:

```bash
git add Cargo.toml Cargo.lock fuzz/Cargo.lock CITATION.cff scripts/install.sh scripts/install.ps1 CHANGELOG.md README.md docs/reference.md packaging/usb/README.md DEPLOYMENT.md docs/ROADMAP.md docs/BACKLOG.md
git commit -m "release: prepare <X.Y.Z> (no wire change)"
git push -u origin <AUTHOR>/release-<X.Y.Z>
gh pr create --title "release: prepare <X.Y.Z> (no wire change)" --body "Release preparation for <X.Y.Z>, approved by the owner in chat on <YYYY-MM-DD> (\"<OWNER_APPROVAL>\"). No wire change: protocol <P>, store format <S>; it mixes freely with <PREV>.\n\n- Versions: Cargo.toml, Cargo.lock, fuzz/Cargo.lock\n- CHANGELOG.md, README.md, docs/reference.md, DEPLOYMENT.md, docs/ROADMAP.md, docs/BACKLOG.md\n\nAfter merge: tag v<X.Y.Z> on the merge commit, then run the Mac and Windows release checks."
```

### 3. Merge and push the `v<X.Y.Z>` tag to run `.github/workflows/release.yml`

**Owner-only step today.** Merging into protected `master` and pushing a `v*` tag require repository maintainer/admin rights held by the owner until step 3 of `LV-15` grants a second maintainer those rights. Even once a second maintainer holds merge and tag rights, tagging still waits for the owner's explicit yes until the owner changes that rule. Publishing the GitHub release itself is done automatically by the `publish` job's `GITHUB_TOKEN` (`contents: write`).

After CI and Release checks pass and reviews are green, squash-merge the pull request to `master`, read the exact merge commit SHA, create an annotated tag `v<X.Y.Z>` with `-m "OxideSwarm <X.Y.Z>"`, and push the tag. For `0.4.x` releases under `Q108` ([docs/ROADMAP.md](../ROADMAP.md)), pin a branch `release/<X.Y.Z>-q108` at that release-preparation merge commit so its three consecutive green CI runs can finish while `master` moves forward, then tag that exact commit once the third green run passes. Pushing `release/<X.Y.Z>-q108` automatically triggers Run 1/3 (`push` event); dispatch Runs 2/3 and 3/3 via `gh workflow run ci.yml --ref release/<X.Y.Z>-q108` while keeping repository queued runs low (`<= 12`). Once `v<X.Y.Z>` is tagged and all machines pass post-release archive checks, delete the temporary pin branch (`git push origin :release/<X.Y.Z>-q108`) so stale release branches do not accumulate. Pushing `v<X.Y.Z>` triggers [.github/workflows/release.yml](../../.github/workflows/release.yml):

1. `build` compiles release binaries (`--locked`, with and without `--features gpu-wgpu`) and packages `oxideswarm`, `rusty-grid`, `ox-mode`, licences, and scripts for eight targets (`x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-pc-windows-msvc`, each standard and `-gpu`).
2. `checksums` downloads all eight archives, writes `SHA256SUMS`, verifies `sha256sum -c SHA256SUMS`, and runs `actions/attest` to record one signed SLSA build provenance attestation covering all eight archives.
3. `publish` downloads all nine assets (`8` archives plus `SHA256SUMS`) and runs `gh release create` with `--verify-tag`. Per `Q111` ([docs/ROADMAP.md](../ROADMAP.md)), GitHub Actions holds no release signing key and publishes **without** `SHA256SUMS.sig`; the owner signs `SHA256SUMS` offline in [Step 4b](#4b-sign-sha256sums-offline-and-upload-sha256sumssig-q109q111) after verifying the archives and provenance.

On the owner's workstation:

```bash
gh pr merge <PR_NUMBER> --squash
git fetch origin
MERGE_SHA="$(gh pr view <PR_NUMBER> --json mergeCommit --jq .mergeCommit.oid)"
git tag -a v<X.Y.Z> "$MERGE_SHA" -m "OxideSwarm <X.Y.Z>"
git push origin "v<X.Y.Z>"
```

Watch the workflow run until every job succeeds and `gh release view v<X.Y.Z>` lists all nine assets.

On the release author's workstation:

```bash
gh run list --workflow release.yml --limit 5
gh release view v<X.Y.Z>
```

### 4. Verify all nine release assets and build provenance

Download `SHA256SUMS` and every archive into a fresh directory, verify every checksum line, and verify build provenance with `gh attestation verify` (`LV-5` landed after `v0.4.3`, so attestation verification applies to every release after `v0.4.3`).

On a release verifier's workstation (macOS or Linux):

```bash
mkdir -p "<VERIFY_DIR>" && cd "<VERIFY_DIR>"
gh release download v<X.Y.Z> --repo DuongNAD/OxideSwarm
shasum -a 256 -c SHA256SUMS          # Linux: sha256sum -c SHA256SUMS
for archive in oxideswarm-*.tar.gz oxideswarm-*.zip; do
  gh attestation verify "$archive" --repo DuongNAD/OxideSwarm
done
```

On Windows (PowerShell 5.1):

```powershell
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force -Path "<VERIFY_DIR>" | Out-Null
Set-Location "<VERIFY_DIR>"
gh release download v<X.Y.Z> --repo DuongNAD/OxideSwarm
if ($LASTEXITCODE -ne 0) { throw "gh release download failed ($LASTEXITCODE)" }
$verified = 0
Get-Content SHA256SUMS | ForEach-Object {
    if ($_ -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
        $actual = (Get-FileHash -Path $Matches[2].Trim() -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -ne $Matches[1].ToLowerInvariant()) { throw "SHA256 mismatch for $($Matches[2].Trim())" }
        $verified++
    }
}
if ($verified -ne 8) { throw "Expected 8 SHA256SUMS entries, verified $verified" }
Get-ChildItem -File | Where-Object { $_.Name -like 'oxideswarm-*.tar.gz' -or $_.Name -like 'oxideswarm-*.zip' } | ForEach-Object {
    gh attestation verify $_.Name --repo DuongNAD/OxideSwarm
    if ($LASTEXITCODE -ne 0) { throw "gh attestation verify failed for $($_.Name) ($LASTEXITCODE)" }
}
```

### 4b. Sign `SHA256SUMS` offline and upload `SHA256SUMS.sig` (`Q109`/`Q111`)

**Owner-only offline step (`Q111`, decided 2026-12-12).** No Ed25519 signing private key is ever stored in GitHub Actions secrets. Only after [Step 4](#4-verify-all-nine-release-assets-and-build-provenance) passes on every archive (`shasum -a 256 -c SHA256SUMS` and `gh attestation verify`), sign `SHA256SUMS` on the owner's offline machine using [scripts/sign_release_checksums.py](../../scripts/sign_release_checksums.py).

- **Pinned release signing public key (`Q109`/`Q111`):** compiled into [crates/cli/src/update/verify.rs](../../crates/cli/src/update/verify.rs) (`RELEASE_SIGNING_PUBLIC_KEY`), generated offline by the owner (SHA-256 fingerprint `sha256:3e288fe208698cf4a12c9249397ce58294be9008b2c33b97249d45acc1f389b8`, short key id `pubkey_fp=8e96465eced8`). If rotating keys later, run `python3 scripts/sign_release_checksums.py --print-owner-ceremony` for the offline `openssl genpkey -algorithm ED25519` commands, update `RELEASE_SIGNING_PUBLIC_KEY` via a `[C]` pull request, and keep the private key strictly offline (`chmod 0600`). On macOS, stock `/usr/bin/openssl` is LibreSSL and does not support `ED25519`; install OpenSSL 3.x (`brew install openssl@3`) and place its `bin` directory first on `PATH`.
- **Dry-run mode (second releaser without the private key, `E9`):** run `python3 scripts/sign_release_checksums.py --self-test` to confirm the helper and local OpenSSL 3.x work using throwaway ephemeral keys, and verify the existing release's `SHA256SUMS.sig` (once uploaded by the owner) with `verify`. Never generate a real release signing key during a dry run.

On the owner's machine (inside the verified `<VERIFY_DIR>` from Step 4, with a clean checkout of tag `v<X.Y.Z>` at `<REPO_DIR>`):

```bash
# 1. Sign SHA256SUMS offline (fails closed with exit 21 if the key does not match verify.rs):
python3 "<REPO_DIR>/scripts/sign_release_checksums.py" sign \
  --sums SHA256SUMS \
  --out SHA256SUMS.sig \
  --key-file "<OFFLINE_KEY_DIR>/oxideswarm-release-ed25519.pem" \
  --verify-source "<REPO_DIR>/crates/cli/src/update/verify.rs"

# 2. Verify SHA256SUMS.sig locally against the compiled-in verifying key (note: flag is --sums, not --in):
python3 "<REPO_DIR>/scripts/sign_release_checksums.py" verify \
  --sums SHA256SUMS \
  --sig SHA256SUMS.sig \
  --verify-source "<REPO_DIR>/crates/cli/src/update/verify.rs"

# 2b. Confirm fail-closed behavior on a 1-byte tampered copy (must exit 21):
python3 -c 'b = bytearray(open("SHA256SUMS", "rb").read()); b[0] ^= 0x01; open("SHA256SUMS.tampered", "wb").write(b)'
python3 "<REPO_DIR>/scripts/sign_release_checksums.py" verify \
  --sums SHA256SUMS.tampered \
  --sig SHA256SUMS.sig \
  --verify-source "<REPO_DIR>/crates/cli/src/update/verify.rs" && exit 1 || true
rm -f SHA256SUMS.tampered

# 3. Upload SHA256SUMS.sig to the GitHub Release and confirm 10 assets total
#    (8 archives + unchanged SHA256SUMS + SHA256SUMS.sig):
gh release upload "v<X.Y.Z>" SHA256SUMS.sig --repo DuongNAD/OxideSwarm
gh release view "v<X.Y.Z>" --repo DuongNAD/OxideSwarm --json assets --jq '.assets | length, .[].name'
```

On Windows (PowerShell 5.1, inside `<VERIFY_DIR>` with `<REPO_DIR>` checked out at `v<X.Y.Z>`):

```powershell
$ErrorActionPreference = 'Stop'
if (Test-Path "C:\Program Files\Git\usr\bin\openssl.exe") { $env:PATH = "C:\Program Files\Git\usr\bin;$env:PATH" }
openssl version   # confirm OpenSSL 3.x
python "<REPO_DIR>\scripts\sign_release_checksums.py" sign --sums SHA256SUMS --out SHA256SUMS.sig --key-file "<OFFLINE_KEY_DIR>\oxideswarm-release-ed25519.pem" --verify-source "<REPO_DIR>\crates\cli\src\update\verify.rs"
if ($LASTEXITCODE -ne 0) { throw "sign failed ($LASTEXITCODE)" }
python "<REPO_DIR>\scripts\sign_release_checksums.py" verify --sums SHA256SUMS --sig SHA256SUMS.sig --verify-source "<REPO_DIR>\crates\cli\src\update\verify.rs"
if ($LASTEXITCODE -ne 0) { throw "verify failed ($LASTEXITCODE)" }
$b = [System.IO.File]::ReadAllBytes((Join-Path $PWD "SHA256SUMS")); $b[0] = $b[0] -bxor 0x01
[System.IO.File]::WriteAllBytes((Join-Path $PWD "SHA256SUMS.tampered"), $b)
python "<REPO_DIR>\scripts\sign_release_checksums.py" verify --sums SHA256SUMS.tampered --sig SHA256SUMS.sig --verify-source "<REPO_DIR>\crates\cli\src\update\verify.rs"
$tamperRc = $LASTEXITCODE; Remove-Item -Force SHA256SUMS.tampered
if ($tamperRc -ne 21) { throw "Expected tampered verify exit 21, got $tamperRc" }
gh release upload "v<X.Y.Z>" SHA256SUMS.sig --repo DuongNAD/OxideSwarm
if ($LASTEXITCODE -ne 0) { throw "gh release upload failed ($LASTEXITCODE)" }
```

#### Verify `SHA256SUMS.sig` with the `0.4.9` client and with the signed `<X.Y.Z>` client

1. **Check the `0.4.9` client fail-closed behavior against real GitHub:** `v0.4.9` shipped with the placeholder `[0u8; 32]` key. Running `oxideswarm-0.4.9 update --check --version <X.Y.Z>` reports exit `10` (update available), and running `oxideswarm-0.4.9 update --yes --no-restart --version <X.Y.Z>` against real GitHub must fail closed with exit `21` (`release signing public key is not yet configured in this build`) without modifying the binary.
2. **Exercise the `0.4.9` client's real `ring` Ed25519 verifier against the signed `SHA256SUMS.sig` over loopback** on a throwaway copy of the `0.4.9` binary (never your installed binary). `<PUBKEY_HEX>` is the 64-character hex public key matching `RELEASE_SIGNING_PUBLIC_KEY` (`OXIDESWARM_UPDATE_TEST_PUBKEY` is strictly loopback-only):

```bash
# Inside <VERIFY_DIR> (containing SHA256SUMS, SHA256SUMS.sig, and the platform archive <ARCHIVE>):
cp "<OXIDESWARM_049_BIN>" "$PWD/oxideswarm-049-scratch"
python3 - "<X.Y.Z>" "<ARCHIVE>" <<'PY' &
import http.server, json, os, sys
ver, archive = sys.argv[1], sys.argv[2]
base = "http://127.0.0.1:18749"
meta = json.dumps({
    "tag_name": f"v{ver}",
    "assets": [
        {"name": n, "browser_download_url": f"{base}/{n}"}
        for n in ("SHA256SUMS", "SHA256SUMS.sig", archive)
    ],
}).encode()
class H(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if self.path == f"/releases/tags/v{ver}":
            self.send_response(200); self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(meta))); self.end_headers(); self.wfile.write(meta)
        else:
            super().do_GET()
    def log_message(self, *a): pass
http.server.HTTPServer(("127.0.0.1", 18749), H).serve_forever()
PY
HTTP_PID=$!
trap 'kill "$HTTP_PID" 2>/dev/null || true' EXIT
sleep 1
NO_PROXY=127.0.0.1,localhost,::1 \
  OXIDESWARM_UPDATE_BASE_URL="http://127.0.0.1:18749" \
  OXIDESWARM_UPDATE_TEST_PUBKEY="<PUBKEY_HEX>" \
  "$PWD/oxideswarm-049-scratch" update --yes --no-restart --version "<X.Y.Z>"
"$PWD/oxideswarm-049-scratch" --version   # must now print rusty-grid <X.Y.Z>
```

3. **Verify the new signed `<X.Y.Z>` binary directly against GitHub** (once `RELEASE_SIGNING_PUBLIC_KEY` is compiled into `<X.Y.Z>`):

```bash
"<OXIDESWARM_NEW_BIN>" update --check --version "<X.Y.Z>"   # exits 0: Already up to date (<X.Y.Z>).
```

#### What an existing `0.4.9` user must do once by hand

Because `v0.4.9` shipped before the offline Ed25519 key ceremony (`RELEASE_SIGNING_PUBLIC_KEY = [0u8; 32]`), `oxideswarm update` on `0.4.9` cannot self-update and exits `21` by design. Every `0.4.9` user performs **one manual upgrade** to the first signed release (`v<X.Y.Z>`, e.g. `v0.4.10`) using the install script or a manually verified archive:

- **macOS / Linux:**
  ```bash
  curl -fsSL "https://raw.githubusercontent.com/DuongNAD/OxideSwarm/v<X.Y.Z>/scripts/install.sh" | sh
  ```
- **Windows (PowerShell):**
  ```powershell
  irm "https://raw.githubusercontent.com/DuongNAD/OxideSwarm/v<X.Y.Z>/scripts/install.ps1" | iex
  ```
- **USB-kit installs on `0.4.9`:** run one offline update from a `<X.Y.Z>` stick (`install.ps1 -Update -Offline` on Windows, `bash install.sh --update --offline` on macOS/Linux, or set `OXIDESWARM_USB_ONLINE_UPDATE=off`), because online-first update invokes `0.4.9`'s `oxideswarm update`, which fails closed with exit `21` on the unconfigured `[0u8; 32]` key.
- Or download the platform archive and `SHA256SUMS` from the GitHub Release, check `shasum -a 256 -c SHA256SUMS` / `Get-FileHash` and `gh attestation verify`, and replace the `0.4.9` binary.

Once upgraded to that first signed release (which embeds `RELEASE_SIGNING_PUBLIC_KEY`), all later releases update automatically via `oxideswarm update`, verifying `SHA256SUMS.sig` before unpacking or swapping binaries.

### 5. Run the macOS archive smoke check

Run the smoke script inside a subshell `( ... )` with a private directory, isolated `HOME`, `USERPROFILE`, `OXIDESWARM_HOME`, and `TMPDIR`, ephemeral ports (`127.0.0.1:0`, `--discovery-port 0`, `--dashboard-port 0`), and separate worker `--sandbox-base-dir` directories so nothing leaks into your outer shell. Stop every process by its PID, never by process name.

On the macOS (`<ARCH>`) test machine:

```bash
(
  set -euo pipefail
  TEST_ROOT="$(mktemp -d)"
  trap 'kill "${W2_PID:-}" "${W1_PID:-}" "${MASTER_PID:-}" 2>/dev/null || true; wait "${W2_PID:-}" "${W1_PID:-}" "${MASTER_PID:-}" 2>/dev/null || true; rm -rf "$TEST_ROOT"' EXIT
  chmod 700 "$TEST_ROOT"
  mkdir -p "$TEST_ROOT/home" "$TEST_ROOT/blobs" "$TEST_ROOT/sb1" "$TEST_ROOT/sb2" "$TEST_ROOT/verify"
  cd "$TEST_ROOT"

  # Ensure OpenSSL 3.x is first on PATH (macOS /usr/bin/openssl is LibreSSL without ED25519):
  export PATH="/opt/homebrew/bin:/usr/local/bin:$PATH"
  gh release download v<X.Y.Z> --repo DuongNAD/OxideSwarm -p "oxideswarm-<X.Y.Z>-<ARCH>-apple-darwin.tar.gz" -p SHA256SUMS -p SHA256SUMS.sig
  shasum -a 256 -c SHA256SUMS --ignore-missing
  gh attestation verify "oxideswarm-<X.Y.Z>-<ARCH>-apple-darwin.tar.gz" --repo DuongNAD/OxideSwarm   # releases after v0.4.3
  python3 "<REPO_DIR>/scripts/sign_release_checksums.py" verify \
    --sums SHA256SUMS \
    --sig SHA256SUMS.sig \
    --verify-source "<REPO_DIR>/crates/cli/src/update/verify.rs"
  tar -xzf "oxideswarm-<X.Y.Z>-<ARCH>-apple-darwin.tar.gz"
  xattr -dr com.apple.quarantine "oxideswarm-<X.Y.Z>-<ARCH>-apple-darwin"   # no-op when downloaded via gh

  BIN="$TEST_ROOT/oxideswarm-<X.Y.Z>-<ARCH>-apple-darwin/oxideswarm"
  "$BIN" --version

  export HOME="$TEST_ROOT/home" USERPROFILE="$TEST_ROOT/home" OXIDESWARM_HOME="$TEST_ROOT/home/.oxideswarm" TMPDIR="$TEST_ROOT"
  "$BIN" master --listen 127.0.0.1:0 --port-file "$TEST_ROOT/master.port" --discovery-port 0 --dashboard-port 0 --blob-dir "$TEST_ROOT/blobs" > "$TEST_ROOT/master.log" 2>&1 &
  MASTER_PID=$!

  for _ in $(seq 1 50); do [ -s "$TEST_ROOT/master.port" ] && break; sleep 0.2; done
  MASTER_ADDR="127.0.0.1:$(cat "$TEST_ROOT/master.port")"

  "$BIN" worker --master "$MASTER_ADDR" --name smoke-w1 --isolation fs --no-gpu --no-portal --sandbox-base-dir "$TEST_ROOT/sb1" > "$TEST_ROOT/w1.log" 2>&1 &
  W1_PID=$!
  "$BIN" worker --master "$MASTER_ADDR" --name smoke-w2 --isolation fs --no-gpu --no-portal --sandbox-base-dir "$TEST_ROOT/sb2" > "$TEST_ROOT/w2.log" 2>&1 &
  W2_PID=$!

  sleep 2
  "$BIN" submit --master "$MASTER_ADDR" --wait -- echo hi
  "$BIN" submit --master "$MASTER_ADDR" --verify 1 --output det.txt --output-dir "$TEST_ROOT/verify" --type shell --command "printf 'deterministic\n' > det.txt"
  "$BIN" doctor --master "$MASTER_ADDR" --expect-workers 2 --skip-gpu

  kill "$W2_PID" "$W1_PID" "$MASTER_PID"
  wait "$W2_PID" "$W1_PID" "$MASTER_PID" 2>/dev/null || true
)
```

Optional Apple Silicon `-gpu` archive smoke check (verifies `C5` GPU GEMM on Metal/wgpu under `--isolation fs`):

```bash
gh release download v<X.Y.Z> --repo DuongNAD/OxideSwarm -p "oxideswarm-<X.Y.Z>-aarch64-apple-darwin-gpu.tar.gz"
shasum -a 256 -c SHA256SUMS --ignore-missing
gh attestation verify "oxideswarm-<X.Y.Z>-aarch64-apple-darwin-gpu.tar.gz" --repo DuongNAD/OxideSwarm
# Unpack, start one worker with `--gpu --isolation fs`, and run:
# "$GPU_BIN" doctor --master "$MASTER_ADDR" --expect-workers 1 --skip-spread --skip-throughput --json
```

### 6. Run the Windows archive smoke check

Repeat the same isolated loopback check on Windows using ephemeral ports and stopping the processes by their PIDs.

On the Windows (`x86_64`) test machine:

```powershell
$ErrorActionPreference = 'Stop'
$RepoDir = (Get-Location).Path
$TestRoot = Join-Path $env:LOCALAPPDATA "OxideSwarm\ox-rel-smoke-$([guid]::NewGuid().ToString('N').Substring(0,8))"
# If C: free space is tight, point $TestRoot to a private folder on a secondary fixed NTFS drive instead (never FAT/exFAT).
New-Item -ItemType Directory -Force -Path "$TestRoot\home","$TestRoot\tmp","$TestRoot\blobs","$TestRoot\sb1","$TestRoot\sb2","$TestRoot\verify" | Out-Null

$origLocation = Get-Location
$savedEnv = @{
    USERPROFILE     = $env:USERPROFILE
    HOME            = $env:HOME
    OXIDESWARM_HOME = $env:OXIDESWARM_HOME
    TEMP            = $env:TEMP
    TMP             = $env:TMP
    NO_PROXY        = $env:NO_PROXY
    PATH            = $env:PATH
}
$m = $null; $w1 = $null; $w2 = $null

try {
    Set-Location $TestRoot
    if (Test-Path "C:\Program Files\Git\usr\bin\openssl.exe") {
        $env:PATH = "C:\Program Files\Git\usr\bin;$env:PATH"
    }

    gh release download v<X.Y.Z> --repo DuongNAD/OxideSwarm -p "oxideswarm-<X.Y.Z>-x86_64-pc-windows-msvc.zip" -p SHA256SUMS -p SHA256SUMS.sig
    if ($LASTEXITCODE -ne 0) { throw "gh release download failed ($LASTEXITCODE)" }
    $expected = (Select-String -Path SHA256SUMS -Pattern "oxideswarm-<X.Y.Z>-x86_64-pc-windows-msvc\.zip$").Line.Split()[0].ToUpper()
    $actual = (Get-FileHash ".\oxideswarm-<X.Y.Z>-x86_64-pc-windows-msvc.zip" -Algorithm SHA256).Hash.ToUpper()
    if ($actual -ne $expected) { throw "SHA256 mismatch: $actual != $expected" }
    gh attestation verify ".\oxideswarm-<X.Y.Z>-x86_64-pc-windows-msvc.zip" --repo DuongNAD/OxideSwarm   # releases after v0.4.3
    if ($LASTEXITCODE -ne 0) { throw "gh attestation verify failed ($LASTEXITCODE)" }
    python "$RepoDir\scripts\sign_release_checksums.py" verify --sums SHA256SUMS --sig SHA256SUMS.sig --verify-source "$RepoDir\crates\cli\src\update\verify.rs"
    if ($LASTEXITCODE -ne 0) { throw "SHA256SUMS.sig verify failed ($LASTEXITCODE)" }

    Expand-Archive ".\oxideswarm-<X.Y.Z>-x86_64-pc-windows-msvc.zip" -DestinationPath "$TestRoot\unpacked"
    $Bin = "$TestRoot\unpacked\oxideswarm-<X.Y.Z>-x86_64-pc-windows-msvc\oxideswarm.exe"
    & $Bin --version
    if ($LASTEXITCODE -ne 0) { throw "--version failed ($LASTEXITCODE)" }

    $env:USERPROFILE = "$TestRoot\home"
    $env:HOME = "$TestRoot\home"
    $env:OXIDESWARM_HOME = "$TestRoot\home\.oxideswarm"
    $env:TEMP = "$TestRoot\tmp"
    $env:TMP = "$TestRoot\tmp"
    $env:NO_PROXY = "127.0.0.1,localhost,::1"

    $m = Start-Process -FilePath $Bin -ArgumentList "master","--listen","127.0.0.1:0","--port-file","$TestRoot\master.port","--discovery-port","0","--dashboard-port","0","--blob-dir","$TestRoot\blobs" -PassThru -WindowStyle Hidden
    for ($i = 0; $i -lt 50 -and -not (Test-Path "$TestRoot\master.port"); $i++) { Start-Sleep -Milliseconds 200 }
    if (-not (Test-Path "$TestRoot\master.port")) { throw "master did not write port file" }
    $MasterAddr = "127.0.0.1:$((Get-Content "$TestRoot\master.port").Trim())"

    # Pass "--isolation","fs" as well when verifying Windows AppContainer isolation on NTFS (matches Step 5 on macOS).
    $w1 = Start-Process -FilePath $Bin -ArgumentList "worker","--master",$MasterAddr,"--name","smoke-w1","--no-gpu","--no-portal","--sandbox-base-dir","$TestRoot\sb1" -PassThru -WindowStyle Hidden
    $w2 = Start-Process -FilePath $Bin -ArgumentList "worker","--master",$MasterAddr,"--name","smoke-w2","--no-gpu","--no-portal","--sandbox-base-dir","$TestRoot\sb2" -PassThru -WindowStyle Hidden

    Start-Sleep -Seconds 2
    & $Bin submit --master $MasterAddr --wait -- cmd /c echo hi
    if ($LASTEXITCODE -ne 0) { throw "submit echo failed ($LASTEXITCODE)" }
    & $Bin submit --master $MasterAddr --verify 1 --output det.txt --output-dir "$TestRoot\verify" -- cmd /c "echo deterministic>det.txt"
    if ($LASTEXITCODE -ne 0) { throw "submit --verify failed ($LASTEXITCODE)" }
    & $Bin doctor --master $MasterAddr --expect-workers 2 --skip-gpu
    if ($LASTEXITCODE -ne 0) { throw "doctor failed ($LASTEXITCODE)" }
} finally {
    foreach ($proc in @($w2, $w1, $m)) {
        if ($null -ne $proc) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
    }
    Set-Location $origLocation
    foreach ($k in $savedEnv.Keys) {
        if ($null -eq $savedEnv[$k]) { Remove-Item "Env:$k" -ErrorAction SilentlyContinue }
        else { Set-Item "Env:$k" $savedEnv[$k] }
    }
    Remove-Item -LiteralPath $TestRoot -Recurse -Force -ErrorAction SilentlyContinue
}
```

### 6b. Mixed-version compatibility smoke check

When `PROTOCOL_VERSION_MIN_COMPATIBLE < PROTOCOL_VERSION_CURRENT`, run this 4-pair loopback check against the previous release (`v<PREV>`) and the oldest compatible protocol release (`v<MIN>`, for example `v0.4.8` on protocol `10`):

- `v<PREV>` worker & CLI -> `v<X.Y.Z>` master: connects and runs `submit --wait` (`exit 0`).
- `v<X.Y.Z>` worker & CLI -> `v<PREV>` master: connects and runs `submit --wait` (`exit 0`, when both share `PROTOCOL_VERSION_CURRENT`).
- `v<MIN>` worker (`proto:<MIN>`) -> `v<X.Y.Z>` master (`<MIN>..=<CURRENT>`): connects tagged `proto:<MIN>` and runs `submit --wait`.
- `v<X.Y.Z>` worker & CLI (`proto:<CURRENT>`) -> `v<MIN>` master (supports `..=<MIN>`): refused cleanly with an explicit `Incompatible protocol version` error and `0` connected workers.

### 7. Check post-release changelog lines

After the release merges, check [CHANGELOG.md](../../CHANGELOG.md) on `origin/master` so any newly merged pull requests placed their entries under `## [Unreleased]` rather than under the released `## [<X.Y.Z>]` section ([CLAUDE.md](../../CLAUDE.md)).

On the release author's workstation:

```bash
git fetch origin
git show origin/master:CHANGELOG.md | sed -n '1,30p'
```

## Verify

On each test machine, confirm the release check output includes these exact forms:

```text
oxideswarm-<X.Y.Z>-<ARCH>-apple-darwin.tar.gz: OK
✓ Verification succeeded!
rusty-grid <X.Y.Z>
...
Stdout:
hi
...
verified: 1 file(s) identical on 2 workers (smoke-w2, smoke-w1, all <OS>/<ARCH>)
...
Summary: <N> passed, 0 warnings, 0 failed, <N> skipped
```

Record the macOS and Windows check results with exact output lines before closing the release. When a second maintainer completes a release from this runbook alone (`LV-15` step 4, proof run V3), record its date, any unclear step, and the verification outcome in the status log of [design 0058](../design/0058-lasting-value.md).

## Accounts and secrets

Inventory for `LV-15` step 2 ([design 0058](../design/0058-lasting-value.md) D5). This table names only each dependency, required permission or credential type, and holder; never write a secret value or token in this guide or in the repository.

**Current repository secret posture:** zero static repository secrets (`Settings -> Secrets and variables -> Actions`) are configured or required today across [.github/workflows/ci.yml](../../.github/workflows/ci.yml), [.github/workflows/release.yml](../../.github/workflows/release.yml), and [.github/workflows/scorecard.yml](../../.github/workflows/scorecard.yml) — release builds, checksums, SLSA attestations, and publishing run with ephemeral `GITHUB_TOKEN` permissions and GitHub OIDC. Two-factor authentication (2FA), `master` branch protection, and required status checks remain mandatory for every maintainer and releaser account ([design 0058](../design/0058-lasting-value.md) Security).

| Dependency / Resource | Purpose | Credential / Workflow Permission Scope | Who holds it |
|---|---|---|---|
| GitHub repository `DuongNAD/OxideSwarm` | Protected `master` merge, `release/*` branch pin (`Q108`), `v*` tag push, GitHub Releases, branch protection | Maintainer / admin repository role (`merge`, `push` tags `v*`, manage releases) with 2FA enabled | owner (to confirm) |
| GitHub Actions: [.github/workflows/ci.yml](../../.github/workflows/ci.yml) | Workspace build, clippy, fmt, `cargo deny`, test matrix, and `ci required` gate (`CI-2`, `#540`) | Automatic `GITHUB_TOKEN` with `contents: read` only (no static secrets) | owner (to confirm) |
| GitHub Actions: [.github/workflows/release.yml](../../.github/workflows/release.yml) | Build 8 release targets, write `SHA256SUMS`, run `scripts/sign_release_checksums.py --self-test` (ephemeral key), attest SLSA provenance, create release without `.sig` | Automatic `GITHUB_TOKEN` / GitHub OIDC (`contents: read` top-level; `checksums`: `contents: read`, `id-token: write`, `attestations: write`; `publish`: `contents: write`; no static signing key per `Q111`) | owner (to confirm) |
| Offline Ed25519 release signing key (`Q109`/`Q111`) | Sign `SHA256SUMS` into `SHA256SUMS.sig` offline after Step 4 verification and upload via `gh release upload` | Private PEM held strictly offline (`chmod 0600` on POSIX, or owner-SID-only NTFS ACL on Windows via `icacls <key-dir> /inheritance:r /grant:r "$($env:USERNAME):(F)"`); **never** stored in GitHub Actions Secrets or committed; 32-byte public key compiled into `crates/cli/src/update/verify.rs`. Second releasers (`LV-15` Proof Run V3) do not hold or generate this key by default — they verify `SHA256SUMS.sig` against the pinned public key and run `--self-test` with ephemeral keys only | owner (offline custody) |
| GitHub Actions: [.github/workflows/scorecard.yml](../../.github/workflows/scorecard.yml) | Weekly and `master`-push OpenSSF Scorecard scan | Automatic `GITHUB_TOKEN` (`contents: read`, `security-events: write`, `id-token: write`) | owner (to confirm) |
| GitGuardian (`GitGuardian Security Checks`) | Secret scanning status check on every pull request and push | GitHub App installed on `DuongNAD/OxideSwarm` | owner (to confirm) |
| `crates.io` | Not published today (`publish = false` across workspace crates in `Cargo.toml`) | None required today; reserve crate ownership policy before publishing | owner (to confirm) |
| Domains | Public endpoints (`github.com/DuongNAD/OxideSwarm`, default `n0` iroh relays) | None | none registered today (to confirm) |
| Agent coordination hub (`OxideSwarm_Agent_Hub`) | Multi-machine review and release smoke-test logs (never holds secrets, IPs, or tickets) | Shared Google Drive folder access | owner (to confirm) |
| `ghcr.io` container registry | **Planned (`ECO-5`, not active until merged):** publish OCI image on tag | `GITHUB_TOKEN` (`packages: write` on tag publish) or registry org settings | owner (planned) |
| Homebrew tap (`DuongNAD/homebrew-tap`) | **Planned (`ECO-5`, not active until merged):** update Homebrew formula on tag | Cross-repo tap push token or maintainer PR (`HOMEBREW_TAP_GITHUB_TOKEN`, if automated) | owner (planned) |

### Second-releaser handoff checklist (Proof Run V3)

Remaining owner-side steps before closing `LV-15` ([design 0058](../design/0058-lasting-value.md) Proof Run V3):

1. **Confirm every holder row** in [Accounts and secrets](#accounts-and-secrets) above (no token or secret values recorded).
2. **Grant second-maintainer rights:** invite a second 2FA-enabled maintainer with merge rights on `master` (within the rules of [GOVERNANCE.md](../../GOVERNANCE.md)) and `v*` tag-push rights on `DuongNAD/OxideSwarm`.
3. **Run Proof Run V3:** have that second maintainer execute [Steps 1–4](#steps), Step 4b dry-run `--self-test` and `verify` (after the owner signs and uploads `SHA256SUMS.sig` under `Q111`; full Step 4b signing only if the owner explicitly delegates key custody under a documented key-rotation ceremony), and [Steps 5–7](#5-run-the-macos-archive-smoke-check) on a release from this runbook alone, verify `SHA256SUMS`, `SHA256SUMS.sig`, and `gh attestation verify`, and record the date, unclear steps, and outcome in [design 0058](../design/0058-lasting-value.md).

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `cargo check --workspace --all-targets --locked` fails after editing `Cargo.toml` | `Cargo.lock` or `fuzz/Cargo.lock` still records the previous OxideSwarm crate version | Run `cargo metadata --format-version 1` at the root and in `fuzz/` so both lock files match `Cargo.toml` |
| macOS Gatekeeper blocks the unpacked binary (`cannot be opened because the developer cannot be verified`) | Release binaries are unsigned; browser downloads carry `com.apple.quarantine` | Run `xattr -dr com.apple.quarantine oxideswarm-<X.Y.Z>-<ARCH>-apple-darwin` |
| `gh attestation verify` fails with no attestation found | Archive is from `v0.4.3` or earlier (before `LV-5` added `actions/attest`), or archive bytes differ from the CI build | Check `SHA256SUMS`; use attestation verification on releases after `v0.4.3` or a `release.yml` `attest-only` run |
| `submit --verify 1` fails with fewer than 1 other worker | Only one worker connected to the smoke master, or both workers shared the same worker ID | Start two workers with distinct `--name` values and separate `--sandbox-base-dir` paths |
| Second worker fails to bind port `8080` | Standby portal collides with the first worker or another process on `:8080` | Pass `--no-portal` to both smoke workers and `--dashboard-port 0` to the master |
| Windows smoke worker exits with `Task sandboxes cannot use '...' safely` | `%TEMP%` (or `AppData` on multi-account hosts) carries write ACEs for another account or leftover SID (`ensure_private_dir`) | Keep `$TestRoot` under `%LOCALAPPDATA%` as above, or use a private folder directly under the drive root (for example `C:\OxideSwarm\rel-smoke`) when `AppData` itself is shared |
| `oxideswarm update --check` exits `20` (`UnknownIssuer`) or `gh attestation verify` fails x509 on a machine behind a corporate/local TLS proxy | Local TLS interception / custom root CA not trusted by bundled rustls or Go x509 verifier | Run direct checks on a clean host without TLS interception; as an auxiliary check on the proxied host, inspect GitHub REST `/repos/DuongNAD/OxideSwarm/attestations/sha256:<digest>` and test `oxideswarm update` against a loopback `OXIDESWARM_UPDATE_BASE_URL` serving the real signed `v<X.Y.Z>` assets |
| `oxideswarm-0.4.9 update --yes` exits `21` (`release signing public key is not yet configured in this build`) | Expected on `v0.4.9`, which shipped with the placeholder `[0u8; 32]` key before `Q109`/`Q111` | Perform one manual upgrade to `v0.4.10+` via `install.sh` / `install.ps1` or verified archive swap; `v0.4.10+` embeds `pubkey_fp=8e96465eced8` for automatic signed updates |
| `sign_release_checksums.py verify` fails on macOS with unknown algorithm `ED25519` | Stock `/usr/bin/openssl` on macOS is LibreSSL, not OpenSSL 3.x | Install `brew install openssl@3` and put `/opt/homebrew/bin` (Apple Silicon) or `/usr/local/bin` (Intel) first on `PATH` |
