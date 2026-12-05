# Run a Node.js test suite in shards

## Goal

Fan out a zero-dependency Node.js (`node:test`) test suite across OxideSwarm workers using `oxideswarm shard`, run each shard inside `--isolation fs` (Windows AppContainer / macOS Seatbelt / Linux Landlock), collect a merged JUnit XML report with `--junit-out`, and confirm content-addressed input deduplication and failure reporting.

## Prerequisites

- **Every targeted worker must already have Node.js `20.17+` or `22+` installed** (supporting the built-in `node:test` `run({ shard })` API and `junit` reporter). OxideSwarm stages your JavaScript source and test files via `--input`, not a Node.js runtime or `node_modules` download — tasks never download programs or npm packages at runtime ([design 0059](../design/0059-first-users.md) D7).
- An OxideSwarm `0.4.7` or later master and two or more connected workers authenticated with `--secret-file` (see [two-machine-cluster.md](two-machine-cluster.md) and [reference.md](../reference.md#complete-flag-reference); never use `--insecure`).
- You can practice on a single Windows machine by setting `<MASTER_IP>` to `127.0.0.1` and running the master (`--listen 127.0.0.1:8088`), workers (each with `--no-portal`, its own `--name`, its own `--sandbox-base-dir`, and on Windows its own `RUSTY_GRID_ACL_GRANT_LOG` / `OXIDESWARM_HOME` when co-located), and client commands from separate terminals.
- Note for Windows `--isolation fs` workers: Node.js installed in `C:\Program Files\nodejs` is already readable inside AppContainer, whereas a user-profile install (such as `nvm-windows` or `fnm` under `%LOCALAPPDATA%`) requires `--isolation-read-dir` pointing to the exact Node.js directory ([design 0074](../design/0074-external-runtime-allowlist-and-gpu-workloads.md)). Pass `--preserve-symlinks --preserve-symlinks-main` to `node.exe` so Node's module loader does not call `lstat` on `C:\` inside AppContainer.

## Steps

### 1. Start two Node.js workers with `--tag node` and `--isolation fs`

Tag workers that have Node.js installed with `--tag node` so `oxideswarm shard --require-tag node` places shards only on matching machines (see [reference.md](../reference.md#oxideswarm-worker-flags)).

On the first Windows worker machine (`node-w1`, PowerShell):

```powershell
oxideswarm.exe worker `
  --master <MASTER_IP>:8088 `
  --name node-w1 `
  --tag node `
  --isolation fs `
  --max-concurrency 2 `
  --sandbox-base-dir "$env:LOCALAPPDATA\OxideSwarm\sandboxes-node-w1" `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret"
```

On the second Windows worker machine (`node-w2`, PowerShell; pass `--no-portal` if both workers share one host):

```powershell
oxideswarm.exe worker `
  --master <MASTER_IP>:8088 `
  --name node-w2 `
  --tag node `
  --isolation fs `
  --max-concurrency 2 `
  --no-portal `
  --sandbox-base-dir "$env:LOCALAPPDATA\OxideSwarm\sandboxes-node-w2" `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret"
```

Verify from the client that both workers appear with `"node"`, `"iso:fs"`, and `"state:connected"`.

On the client machine (PowerShell):

```powershell
oxideswarm.exe workers `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --json
```

### 2. Prepare a zero-dependency `node:test` project and shard entrypoint

Create a small ES module (`math.mjs`), four test files under `tests\`, and a short `run-shard.mjs` entrypoint that reads `OX_SHARD_INDEX` and `OX_SHARD_TOTAL` (injected by `oxideswarm shard`, see [sharded-runs.md](sharded-runs.md)) and runs Node's built-in `run({ files, isolation: 'none', shard: { index, total } })` in-process while writing `junit.xml`.

On the client machine (create `math.mjs`):

```javascript
export function add(a, b) { return a + b; }
export function clamp(x, lo, hi) { return Math.min(hi, Math.max(lo, x)); }
export function mean(xs) { return xs.reduce((a, b) => a + b, 0) / xs.length; }
```

On the client machine (create `tests\add.test.mjs`, `tests\clamp.test.mjs`, `tests\mean.test.mjs`, and `tests\shard_env.test.mjs`):

```javascript
// tests/add.test.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import { add } from '../math.mjs';

test('add sums positive numbers', () => { assert.equal(add(2, 3), 5); });
test('add handles negative numbers', () => { assert.equal(add(-4, 9), 5); });
```

```javascript
// tests/clamp.test.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import { clamp } from '../math.mjs';

test('clamp enforces lower bound', () => { assert.equal(clamp(-5, 0, 10), 0); });
test('clamp enforces upper bound', () => { assert.equal(clamp(42, 0, 10), 10); });
```

```javascript
// tests/mean.test.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import { mean } from '../math.mjs';

test('mean computes average', () => { assert.equal(mean([10, 20, 30]), 20); });
test('mean handles decimals', () => { assert.equal(mean([1, 2]), 1.5); });
```

```javascript
// tests/shard_env.test.mjs
import test from 'node:test';
import assert from 'node:assert/strict';

test('OX_SHARD_INDEX and OX_SHARD_TOTAL are valid', () => {
  const idx = Number(process.env.OX_SHARD_INDEX);
  const tot = Number(process.env.OX_SHARD_TOTAL);
  assert.ok(Number.isInteger(idx) && idx >= 1 && idx <= tot, `bad shard ${idx}/${tot}`);
});
```

On the client machine (create `run-shard.mjs`):

```javascript
import { createWriteStream, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { run } from 'node:test';
import { junit, spec } from 'node:test/reporters';

const index = Number(process.env.OX_SHARD_INDEX || '1');
const total = Number(process.env.OX_SHARD_TOTAL || '1');
const files = readdirSync('tests')
  .filter((f) => f.endsWith('.test.mjs'))
  .sort()
  .map((f) => join('tests', f));

let failed = false;
const stream = run({ files, isolation: 'none', shard: { index, total } });
stream.on('test:fail', () => { failed = true; });
stream.compose(spec).pipe(process.stdout);
const out = createWriteStream('junit.xml');
const done = new Promise((resolve, reject) => {
  out.on('finish', resolve);
  out.on('error', reject);
});
stream.compose(junit).pipe(out);
await done;
process.exit(failed ? 1 : 0);
```

### 3. Run the suite in two shards and merge JUnit XML

Use `oxideswarm shard --count 2` with `--require-tag node`, `--require-isolation fs`, `--input .:.`, and `--junit-out .\reports\node-junit.xml` (see [reference.md](../reference.md#command-line-reference)). On Windows with `--isolation fs`, pass `--preserve-symlinks --preserve-symlinks-main` to `node.exe`.

On the client machine (PowerShell, inside the project directory):

```powershell
oxideswarm.exe shard `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --count 2 `
  --require-tag node `
  --require-isolation fs `
  --timeout-secs 60 `
  --input .:. `
  --junit-out .\reports\node-junit.xml `
  --output-dir .\reports `
  -- node.exe --preserve-symlinks --preserve-symlinks-main run-shard.mjs
```

Expected output (first run, cold blob cache):

```text
Inputs: 6 files (2.1 KiB); sent 7 of 7 blobs (2.5 KiB), 0 already on the master
Shards: 2 completed, 0 failed (2 total)
  [1/2] shard-01 -> completed (worker node-w2, exit 0, 173ms)
  [2/2] shard-02 -> completed (worker node-w1, exit 0, 171ms)
JUnit: .\reports\node-junit.xml -> 7 tests, 0 failures, 0 errors, 0 skipped (0.002s)
Tasks: 2 finished, 0 failed, on 2 machines
Waited: <W> s    Sum of task times: <S> s
```

### 4. Re-run unchanged inputs and verify failure reporting with `--fail-fast`

Repeating the exact command from Step 3 skips every file upload (`sent 0 of 7 blobs (0 B), 7 already on the master`) because content-addressed BLAKE3 blobs are already cached on the master and workers.

To confirm failure propagation, add a failing test file (`tests\fail_check.test.mjs`) and run with `--fail-fast`.

On the client machine (PowerShell):

```powershell
@'
import test from 'node:test';
import assert from 'node:assert/strict';
test('intentional failure demo', () => { assert.equal(2 + 2, 5); });
'@ | Set-Content -Encoding UTF8 .\tests\fail_check.test.mjs

oxideswarm.exe shard `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --count 2 `
  --fail-fast `
  --require-tag node `
  --require-isolation fs `
  --timeout-secs 60 `
  --input .:. `
  --junit-out .\reports-fail\node-junit.xml `
  --output-dir .\reports-fail `
  -- node.exe --preserve-symlinks --preserve-symlinks-main run-shard.mjs
```

`oxideswarm shard` uploads only the changed manifest and new file (`sent 2 of 8 blobs`), exits `1`, prints the `AssertionError [ERR_ASSERTION]: 4 !== 5` stack trace, and writes `8 tests, 1 failures, 0 errors, 0 skipped` into the merged JUnit XML. Remove `tests\fail_check.test.mjs` afterward.

If you later stop all workers and turn off `--isolation fs` on a Windows host, run `windows\revoke-isolation-acls.ps1` against each worker's ACL grant manifest to clean up `oxideswarm.toolchain` capability SIDs.

## Verify

On the client machine (PowerShell), inspect the merged JUnit XML from Step 3 and verify all seven tests across both shards are present with zero failures:

```powershell
Get-Content .\reports\node-junit.xml
```

Expected merged JUnit XML:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="oxideswarm-shard" tests="7" failures="0" errors="0" skipped="0" time="0.001796">
  <testsuite name="default">
    <testcase name="add sums positive numbers" time="0.000630" classname="test"/>
    <testcase name="add handles negative numbers" time="0.000102" classname="test"/>
    <testcase name="mean computes average" time="0.000097" classname="test"/>
    <testcase name="mean handles decimals" time="0.000078" classname="test"/>
  </testsuite>
  <testsuite name="default">
    <testcase name="clamp enforces lower bound" time="0.000642" classname="test"/>
    <testcase name="clamp enforces upper bound" time="0.000095" classname="test"/>
    <testcase name="OX_SHARD_INDEX and OX_SHARD_TOTAL are valid" time="0.000152" classname="test"/>
  </testsuite>
</testsuites>
```

### Recorded run

Run on 2026-12-04 between 17:21:08 and 17:21:15 UTC on a Windows 11 laptop using an isolated loopback cluster (ephemeral TCP and dashboard ports, `--discovery-port 0`, `--state-dir`, `--secret-file`, no `--insecure`, separate `OXIDESWARM_HOME` / `RUSTY_GRID_ACL_GRANT_LOG` per co-located worker) built from `origin/master` commit `10e5cd8e` (`rusty-grid 0.4.7`):

| Field | Value |
|---|---|
| Host hardware and OS | Laptop with 12 logical CPU cores, 16 GB RAM, Windows 11 x86_64 |
| Release / binary | `rusty-grid 0.4.7` (`10e5cd8e`, debug build) |
| Node.js runtime | Node.js `v22.22.2` (`C:\Program Files\nodejs\node.exe`) |
| Workers | `node-w1` and `node-w2` (`--tag node --isolation fs --max-concurrency 2 --no-gpu`) |

| Scenario | Command focus | Client exit | Wall clock | Worker times | Result |
|---|---|---|---|---|---|
| Cold shard run (`--count 2`) | `--require-tag node --require-isolation fs --junit-out` | `0` | `0.365 s` (`Waited: 0.340 s`) | `173 ms` (`node-w2`), `171 ms` (`node-w1`) | Uploaded `7` of `7` blobs (`2.5 KiB`); merged JUnit `7 tests, 0 failures, 0 errors, 0 skipped` across 2 workers |
| Warm rerun (`--count 2`) | Unchanged inputs, same shard command | `0` | `0.285 s` (`Waited: 0.262 s`) | `150 ms` (`node-w2`), `148 ms` (`node-w1`) | `sent 0 of 7 blobs (0 B), 7 already on the master`; merged JUnit `7 tests, 0 failures, 0 errors, 0 skipped` |
| Intentional failure (`--fail-fast`) | Added `tests\fail_check.test.mjs` (`2 + 2 === 5`) | `1` | `0.379 s` (`Waited: 0.353 s`) | `223 ms` (`node-w2`, exit `1`), `205 ms` (`node-w1`, exit `0`) | Uploaded `2` of `8` blobs (`640 B`, `6` already on master); merged JUnit `8 tests, 1 failures, 0 errors, 0 skipped` |

After stopping both workers, `windows\revoke-isolation-acls.ps1 -ManifestPath <LOG> -RemoveManifest` exited `0` for both worker manifests and removed every temporary `oxideswarm.toolchain` capability SID.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `Error: EPERM: operation not permitted, lstat 'C:\'` under Windows `--isolation fs` | Node.js's default module loader calls `fs.realpathSync` starting at `C:\`, which Windows AppContainer blocks | Pass `--preserve-symlinks --preserve-symlinks-main` to `node.exe`. |
| `spawnSync C:\Program Files\nodejs\node.exe ENOENT` inside a shard task under Windows `--isolation fs` | Node's default `node --test` isolation spawns nested `node.exe` child processes per test file | Run `import { run } from 'node:test'` with `isolation: 'none'` in-process (as in `run-shard.mjs` above) so no nested `node.exe` process is spawned. |
| `program 'node.exe' was not found in PATH` under `--isolation fs` | Node.js is installed under a user profile folder (`%LOCALAPPDATA%` / `nvm-windows` / `fnm`) not readable by AppContainer | Start the worker with `--isolation-read-dir` pointing to the exact Node.js directory (never `%LOCALAPPDATA%` itself), and ensure it is on `PATH`. |
| Co-located Windows `--isolation fs` workers corrupt `windows_acl_grants.txt` during concurrent startup | Both workers share one default `%USERPROFILE%\.oxideswarm\windows_acl_grants.txt` manifest | Give each co-located worker its own `RUSTY_GRID_ACL_GRANT_LOG` (or `OXIDESWARM_HOME`) and `--sandbox-base-dir`. |
| `node:test` rejects `shard` or `junit` reporter | Worker runs an older Node.js release before `20.17` / `22` | Upgrade the worker's Node.js runtime to `20.17+` or `22+`, or partition test filenames manually using `OX_SHARD_INDEX` and `OX_SHARD_TOTAL`. |
