# Run a verified deterministic parameter sweep on the grid

## Goal

Fan out a deterministic Python parameter sweep across isolated workers with `oxideswarm shard`, and independently cross-check critical simulation arms across two workers using `oxideswarm submit --verify <N>` and `--verify-file` (`VERIFY-1` / `VERIFY-2`, [design 0089](../design/0089-anima-engine-first-workload.md)) so non-deterministic or corrupted results fail loudly with exit code `4`.

## Prerequisites

- An OxideSwarm cluster (`0.4.7` or later) with cluster authentication (`--secret-file`, `OXIDESWARM_SECRET_FILE`, or `~/.oxideswarm/cluster.secret`) and **at least two connected workers sharing the same operating system and CPU architecture** (by default `--verify <N>` runs replicas only on workers matching the first worker's `os:` and `arch:` tags so cross-platform floating-point differences do not cause false mismatches; pass `--verify-any-system` only when outputs are guaranteed bit-identical across OS/architectures).
- Python 3 installed on every worker host (`tool:python` probed at start-up; see [docs/reference.md](../reference.md#oxideswarm-worker-flags)). This guide uses only the Python 3 standard library (`argparse`, `csv`, `hashlib`, `json`, `math`, `os`, `pathlib`, `random`).
- Every worker started with `--isolation fs` (no `--insecure`). Because the tasks read only staged inputs and write only to their sandbox `out/` directory, no outbound network access is needed (`--isolation fs+net` also works).

## Steps

### 1. Start two isolated workers with Python available

On macOS or Linux workers (run on two hosts, or with distinct `--name` and private `--sandbox-base-dir` paths when testing locally):

```bash
oxideswarm worker \
  --master <MASTER_IP>:8088 \
  --name sweep-w1 \
  --isolation fs \
  --max-concurrency 2 \
  --no-gpu --no-portal \
  --secret-file ~/.oxideswarm/cluster.secret
```

On Windows workers where Python lives under `%LOCALAPPDATA%\Programs\Python\Python313`, allowlist that specific interpreter directory read-only with `--isolation-read-dir` (see [docs/reference.md](../reference.md#oxideswarm-worker-flags) and [gpu-workloads.md](gpu-workloads.md)):

```powershell
oxideswarm.exe worker `
  --master <MASTER_IP>:8088 `
  --name sweep-w1 `
  --isolation fs `
  --isolation-read-dir "$env:LOCALAPPDATA\Programs\Python\Python313" `
  --max-concurrency 2 `
  --no-gpu --no-portal `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret"
```

Start a second worker (`sweep-w2`) with the same isolation settings so `oxideswarm workers` reports at least two connected workers on the same OS/architecture:

```bash
oxideswarm workers --master <MASTER_IP>:8088 --secret-file ~/.oxideswarm/cluster.secret
```

When you finish using `--isolation fs` with `--isolation-read-dir` on Windows, stop the workers and revoke the `oxideswarm.toolchain` NTFS ACL grants recorded in `windows_acl_grants.txt`:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File windows\revoke-isolation-acls.ps1
```

### 2. Prepare a deterministic parameter-sweep script and input table

Create `sweep.py` and `params.csv` in a local working directory on the client machine. Note that `oxideswarm shard` sets `OX_SHARD_INDEX` as **1-based** (`1..=OX_SHARD_TOTAL`), so modulo partitioning uses `(idx - 1)`:

```python
# sweep.py — zero-dependency deterministic Monte Carlo parameter sweep
import argparse, csv, hashlib, json, math, os, pathlib, random, sys

def run_arm(arm_id: str, seed: int, samples: int, nondet: bool = False) -> dict:
    rng = random.Random(seed)
    inside = 0
    for _ in range(samples):
        x = rng.random()
        y = rng.random()
        if x * x + y * y <= 1.0:
            inside += 1
    pi_est = 4.0 * inside / samples
    row = {
        "arm_id": arm_id,
        "seed": seed,
        "samples": samples,
        "inside": inside,
        "pi_estimate": f"{pi_est:.10f}",
        "abs_error": f"{abs(pi_est - math.pi):.10f}",
    }
    if nondet:
        row["nondet_nonce"] = os.urandom(8).hex()
    return row

def sha256_file(path: pathlib.Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()

def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=["shard", "arm", "nondet"], required=True)
    ap.add_argument("--params", default="params.csv")
    ap.add_argument("--arm-id", default="A03")
    ap.add_argument("--seed", type=int, default=1003)
    ap.add_argument("--samples", type=int, default=200000)
    args = ap.parse_args()

    out_dir = pathlib.Path("out")
    out_dir.mkdir(parents=True, exist_ok=True)

    if args.mode == "shard":
        idx = int(os.environ.get("OX_SHARD_INDEX", "1"))
        total = int(os.environ.get("OX_SHARD_TOTAL", "1"))
        with open(args.params, newline="", encoding="utf-8") as f:
            rows = list(csv.DictReader(f))
        mine = [r for i, r in enumerate(rows) if i % total == (idx - 1)]
        results = [run_arm(r["arm_id"], int(r["seed"]), int(r["samples"])) for r in mine]
        out_csv = out_dir / f"shard_{idx}.csv"
        with open(out_csv, "w", newline="", encoding="utf-8") as f:
            w = csv.DictWriter(
                f,
                fieldnames=["arm_id", "seed", "samples", "inside", "pi_estimate", "abs_error"],
            )
            w.writeheader()
            w.writerows(results)
        print(f"shard {idx}/{total}: computed {len(results)} arms -> {out_csv} sha256={sha256_file(out_csv)[:16]}")
        return 0

    res = run_arm(args.arm_id, args.seed, args.samples, nondet=(args.mode == "nondet"))
    out_json = out_dir / f"arm_{args.arm_id}.json"
    out_json.write_text(json.dumps(res, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    digest = sha256_file(out_json)
    checksums = out_dir / "checksums.sha256"
    checksums.write_text(f"{digest}  arm_{args.arm_id}.json\n", encoding="utf-8")
    print(f"arm {args.arm_id}: pi={res['pi_estimate']} err={res['abs_error']} sha256={digest[:16]}")
    return 0

if __name__ == "__main__":
    sys.exit(main())
```

Create a 12-arm `params.csv` (`A01`–`A12`, seeds `1001`–`1012`, `150000` samples each):

```csv
arm_id,seed,samples
A01,1001,150000
A02,1002,150000
...
A12,1012,150000
```

### 3. Fan out the parameter sweep across workers with `oxideswarm shard`

Submit the 12 arms across 2 shards under `--require-isolation fs` and `--require-tool python`, harvesting each shard's CSV into `./out_shard` (on Windows workers where `python.exe` is allowlisted under `%LOCALAPPDATA%`, pass its full path after `--`):

```bash
oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --count 2 \
  --require-isolation fs \
  --require-tool python \
  --input sweep.py \
  --input params.csv \
  --output "out/shard_*.csv" \
  --output-dir ./out_shard \
  -- python3 sweep.py --mode shard --params params.csv
```

Both workers run concurrently (`shard-01` computes rows `A01, A03, A05, A07, A09, A11`; `shard-02` computes `A02, A04, A06, A08, A10, A12`), and the client saves both CSV files under `./out_shard`.

### 4. Independently cross-check a full output file with `submit --verify 1`

Use `--verify 1` (client-side only, no wire change) to re-run a critical simulation arm on one other connected worker of the same OS/architecture and compare every declared `--output` file by BLAKE3 digest. Pass `--json` to inspect the structured `verify` report:

```bash
oxideswarm submit \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --require-isolation fs \
  --require-tool python \
  --input sweep.py \
  --output "out/arm_A03.json" \
  --output-dir ./out_verify \
  --verify 1 \
  --json \
  -- python3 sweep.py --mode arm --arm-id A03 --seed 1003 --samples 200000
```

Because `sweep.py` was already uploaded in step 3, the content-addressed blob store uploads `0` new bytes (`sent 0 of 1 blobs`). When both workers produce byte-identical `out/arm_A03.json` blobs, `submit` exits `0` with `"verify": { "status": "verified", "replicas": 1, "differing": [], ... }`. Note that the top-level run summary (`waited_ms`, `task_time_sum_ms`, `machines`) covers only the initial submitted task, before `--verify` replicas run.

### 5. Verify via a compact checksum manifest (`--verify-file`)

When an arm produces large artifacts and you only need to compare a compact manifest file byte-for-byte across workers without declaring every artifact in `--output`, pass `--verify-file <PATH>` (a single sandbox file path, not a glob):

```bash
oxideswarm submit \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --require-isolation fs \
  --require-tool python \
  --input sweep.py \
  --verify 1 \
  --verify-file "out/checksums.sha256" \
  -- python3 sweep.py --mode arm --arm-id A07 --seed 1007 --samples 200000
```

`oxideswarm` fetches and compares only `out/checksums.sha256` across the primary worker and replica, printing `verified: 1 file(s) identical on 2 workers (...)` and exiting `0`.

## Verify

Confirm that `--verify 1` catches non-deterministic or diverging output by running `--mode nondet` (which embeds `os.urandom(8)` in `out/arm_BAD.json`):

```bash
oxideswarm submit \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --require-isolation fs \
  --require-tool python \
  --input sweep.py \
  --output "out/arm_BAD.json" \
  --output-dir ./out_mismatch \
  --verify 1 \
  -- python3 sweep.py --mode nondet --arm-id BAD --seed 1099 --samples 50000
echo "exit=$?"
```

Expected: both workers finish with task exit code `0`, then the verifier compares their BLAKE3 digests, prints `mismatch: 1 of 1 file(s) differ across 2 workers (...)` with each worker's 16-hex BLAKE3 prefix, and exits with code **`4`** (`MISMATCH_EXIT_CODE` in `crates/cli/src/verify.rs`).

### Recorded run

- **Date:** 2026-12-05 (UTC)
- **Release & commit:** `rusty-grid 0.4.7` built from `0e3f581c` (debug binary)
- **Machine:** Windows 11 Home (`x86_64`), Intel Core i7-1355U (10 cores / 12 threads), 16 GB RAM, Python `3.13.3`
- **Cluster:** 1 authenticated loopback master (`127.0.0.1:<ephemeral>`, `--secret-file`, zero `--insecure`) + 2 Windows AppContainer workers (`sweep-w1`, `sweep-w2`, `--isolation fs --isolation-read-dir <Python313> --max-concurrency 2 --no-gpu --no-portal`)

| Scenario | Command highlights | Exit code | Wall time | Observed result |
|---|---|---:|---:|---|
| 1. Sharded 12-arm sweep | `shard --count 2 --require-isolation fs --require-tool python --output "out/shard_*.csv"` | `0` | `32.275 s` | `2 completed, 0 failed` (`sweep-w2`: `shard-01` 6 arms `32,128 ms`, `sha256=b154dbbafe5e75ea`; `sweep-w1`: `shard-02` 6 arms `32,120 ms`, `sha256=4f1f1419a32edfe2`; `Waited: 32.242 s`, `Sum of task times: 64.248 s`) |
| 2. Deterministic `--verify 1 --output --json` | `submit --verify 1 --output "out/arm_A03.json" --json` (`A03`, `200,000` samples) | `0` | `54.447 s` | `sent 0 of 1 blobs (0 B)`; `arm A03: pi=3.1440600000`; JSON `verify.status = "verified"`, `replicas = 1`, `workers = [sweep-w1, sweep-w2]` (`windows/x86_64`), `differing = []`, BLAKE3 `0bfe4060b3dada2b...` (`151 B`) |
| 3. Compact `--verify-file` check | `submit --verify 1 --verify-file "out/checksums.sha256"` (`A07`, `200,000` samples) | `0` | `52.651 s` | `sent 0 of 1 blobs (0 B)`; `arm A07: pi=3.1343000000`; `verified: 1 file(s) identical on 2 workers (sweep-w1, sweep-w2, all windows/x86_64)` (BLAKE3 `2e5579e03a77`, `80 B`) |
| 4. Non-deterministic mismatch | `submit --verify 1 --output "out/arm_BAD.json"` (`--mode nondet`, `50,000` samples) | **`4`** | `52.561 s` | `mismatch: 1 of 1 file(s) differ across 2 workers (sweep-w2, sweep-w1, all windows/x86_64)` (`sweep-w2: 14d3e1d8d5f1bd80`, `sweep-w1: e6a568a3816e4edf`) |

Post-run Windows cleanup verified: stopping both workers and running `windows/revoke-isolation-acls.ps1` against both worker manifests plus `<Python313>` exited `0`, and `icacls <Python313>` confirmed `0` remaining `oxideswarm` / `S-1-15-3-` capability SIDs.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| One shard computes `0` rows while another computes half the table | `OX_SHARD_INDEX` is **1-based** (`1..=OX_SHARD_TOTAL`), not 0-based | Partition rows with `i % total == (idx - 1)` instead of `i % total == idx` |
| `submit --verify 1` exits `1` reporting not enough matching workers | Only one worker is connected, or the second worker runs a different OS/architecture | Start a second worker on the same OS/architecture, or pass `--verify-any-system` if outputs are bit-identical across systems |
| `--verify cannot be combined with --worker` or `--verify` fails with `--matrix` | `--verify` selects distinct workers itself (`crates/cli/src/verify.rs`) and cannot be combined with `--worker` or `--matrix` | Remove `--worker` / `--matrix` and constrain placement with `--require-isolation`, `--require-tool`, `--require-tag`, `--os`, or `--arch` instead |
| `--verify-file names one file, not a pattern` | A glob (`*`, `?`, `[`) was passed to `--verify-file` | Pass a single relative file path (for example `out/checksums.sha256`), or use `--output "out/*.json"` for multiple files |
| `submit --verify 1` exits `4` (`mismatch`) on a deterministic algorithm | Outputs embed timestamps, PIDs, unsorted dictionary/directory iteration, or host-dependent newlines | Sort JSON keys and file lists, omit timestamps/paths, write LF newlines (`\n`), and seed RNGs explicitly |
| Windows `--isolation fs` refuses `--sandbox-base-dir` (`refusing to rewrite the DACL of user folder`) | Custom `--sandbox-base-dir` points to a non-allowlisted folder inside `%USERPROFILE%` | Use a dedicated subdirectory under `%TEMP%`, `%LOCALAPPDATA%\OxideSwarm\sandboxes`, or `%USERPROFILE%\.oxideswarm\sandboxes` |
