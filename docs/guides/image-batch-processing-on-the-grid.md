# Process an image batch across workers

## Goal

Resize and transcode a batch of PNG images into WebP thumbnails across multiple OxideSwarm workers under `--isolation fs` using `oxideswarm shard`, verify deterministic content-addressed re-runs, and surface corrupt inputs with `--fail-fast`.

## Prerequisites

- **Every target worker must already have Python 3 and Pillow (`PIL`) installed.** OxideSwarm stages your processing script and input image files via `--input`, not Python interpreters or third-party `pip` packages, and confined tasks cannot download packages at runtime.
- An OxideSwarm `0.4.7` or later master and one or more workers authenticated with `--secret-file` (see [two-machine-cluster.md](two-machine-cluster.md) and [reference.md](../reference.md#complete-flag-reference); never use `--insecure`).
- You can practice on a single Windows machine by setting `<MASTER_IP>` to `127.0.0.1` and running the master (`--listen 127.0.0.1:8088`), two workers (each with `--no-portal`, its own `--name`, and its own `--sandbox-base-dir`), and client commands from separate terminals.
- On Windows workers with `--isolation fs`, if Python is installed inside a user profile directory (for example `%LOCALAPPDATA%\Programs\Python\Python313`), pass `--isolation-read-dir` pointing to that exact version directory so AppContainer tasks can read `python.exe` and `Lib\site-packages\PIL` ([design 0074](../design/0074-external-runtime-allowlist-and-gpu-workloads.md)).

## Steps

### 1. Start isolated workers with Python and Pillow

On Windows worker 1 (`img-w1`, PowerShell):

```powershell
oxideswarm.exe worker `
  --master <MASTER_IP>:8088 `
  --name img-w1 `
  --isolation fs `
  --isolation-read-dir "$env:LOCALAPPDATA\Programs\Python\Python313" `
  --max-concurrency 2 `
  --no-portal `
  --sandbox-base-dir "$env:LOCALAPPDATA\OxideSwarm\img-w1-sandboxes" `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret"
```

On Windows worker 2 (`img-w2`, PowerShell):

```powershell
oxideswarm.exe worker `
  --master <MASTER_IP>:8088 `
  --name img-w2 `
  --isolation fs `
  --isolation-read-dir "$env:LOCALAPPDATA\Programs\Python\Python313" `
  --max-concurrency 2 `
  --no-portal `
  --sandbox-base-dir "$env:LOCALAPPDATA\OxideSwarm\img-w2-sandboxes" `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret"
```

On Linux or macOS workers, start each worker with `--isolation fs`, `--max-concurrency 2`, and `--secret-file ~/.oxideswarm/cluster.secret` (add `--isolation-read-dir <VENV_DIR>` if Pillow is installed inside a virtual environment outside system paths).

On the client machine (PowerShell), verify both workers are connected with `iso:fs` and `tool:python`:

```powershell
oxideswarm.exe workers `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --json
```

### 2. Create a shard-aware Pillow script and sample images

Because `oxideswarm shard` injects `OX_SHARD_INDEX` (1-based, `1..=OX_SHARD_TOTAL`) and `OX_SHARD_TOTAL` into every task environment ([sharded-runs.md](sharded-runs.md)), a Python script that reads those variables from `os.environ` runs directly via `--command` without needing `--shell`.

On the client machine, save `scripts/process_images.py`:

```python
"""Shard-aware batch image processor using Pillow (PIL)."""
import argparse
import hashlib
import json
import os
import pathlib
import sys
from PIL import Image, ImageOps


def process_one(src: pathlib.Path, out_dir: pathlib.Path, width: int, height: int, fmt: str) -> dict:
    with Image.open(src) as im:
        im.verify()
    with Image.open(src) as im:
        rgb = im.convert("RGB")
        thumb = ImageOps.fit(rgb, (width, height), method=Image.Resampling.LANCZOS)
        ext = "webp" if fmt.lower() == "webp" else fmt.lower()
        dest = out_dir / f"{src.stem}_{width}x{height}.{ext}"
        save_kwargs = {"quality": 82} if ext == "webp" else {}
        thumb.save(dest, format=fmt.upper(), **save_kwargs)
    raw = dest.read_bytes()
    return {
        "source": src.name,
        "output": dest.name,
        "size": [width, height],
        "bytes": len(raw),
        "sha256": hashlib.sha256(raw).hexdigest()[:16],
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--input", type=pathlib.Path, default=None)
    ap.add_argument("--input-dir", type=pathlib.Path, default=None)
    ap.add_argument("--out-dir", type=pathlib.Path, required=True)
    ap.add_argument("--width", type=int, default=160)
    ap.add_argument("--height", type=int, default=120)
    ap.add_argument("--format", default="webp")
    args = ap.parse_args()

    args.out_dir.mkdir(parents=True, exist_ok=True)
    if args.input is not None:
        files = [args.input]
    elif args.input_dir is not None:
        files = sorted(
            p for p in args.input_dir.iterdir()
            if p.is_file() and p.suffix.lower() in {".png", ".jpg", ".jpeg", ".bmp"}
        )
    else:
        print("Error: pass --input or --input-dir", file=sys.stderr)
        return 2

    shard_idx = int(os.environ.get("OX_SHARD_INDEX", "1"))
    shard_total = int(os.environ.get("OX_SHARD_TOTAL", "1"))
    mine = [f for i, f in enumerate(files) if (i % shard_total) + 1 == shard_idx]

    records = []
    for f in mine:
        records.append(process_one(f, args.out_dir, args.width, args.height, args.format))

    manifest = {
        "shard_index": shard_idx,
        "shard_total": shard_total,
        "processed": len(records),
        "outputs": records,
    }
    (args.out_dir / f"shard_{shard_idx}_manifest.json").write_text(
        json.dumps(manifest, indent=2), encoding="utf-8"
    )
    print(f"shard {shard_idx}/{shard_total}: processed {len(records)} image(s)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
```

On the client machine (PowerShell), generate eight deterministic `640x480` PNG images under `images/`:

```powershell
python -c "import pathlib; from PIL import Image, ImageDraw; d = pathlib.Path('images'); d.mkdir(exist_ok=True); cols = [(220,40,40),(40,180,60),(40,90,220),(230,180,30),(180,50,200),(30,190,190),(230,120,40),(120,140,160)]; [Image.new('RGB', (640, 480), c).save(d / f'frame_{i:02d}.png', format='PNG') for i, c in enumerate(cols)]"
```

### 3. Smoke-test one image with `oxideswarm submit`

Before fanning out a full batch, verify that one isolated worker can import Pillow and return a valid WebP output (see [reference.md](../reference.md#oxideswarm-submit-flags)).

On the client machine (PowerShell):

```powershell
oxideswarm.exe submit `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --require-isolation fs `
  --input .\images\frame_00.png:frame_00.png `
  --input .\scripts\process_images.py:scripts/process_images.py `
  --output "out/*" `
  --output-dir .\out-single `
  --wait `
  --json `
  --command python.exe -- `
  scripts/process_images.py --input frame_00.png --out-dir out --width 160 --height 120 --format webp
```

The command uploads two blobs (`frame_00.png` and `scripts/process_images.py`), runs under `--isolation fs`, and writes `.\out-single\out\frame_00_160x120.webp` and `.\out-single\out\shard_1_manifest.json`.

### 4. Fan out the batch across workers with `oxideswarm shard`

Use `oxideswarm shard --count 2` ([reference.md](../reference.md#inspection-mapreduce-doctor-secret-mode--mcp-subcommands)) to spread the directory across both connected workers via slot-weighted round-robin. Each shard receives the staged `images/` directory and `scripts/process_images.py`, processes only the files matching `(i % OX_SHARD_TOTAL) + 1 == OX_SHARD_INDEX`, and saves its outputs under `.\out-cold\shard-01\out\` and `.\out-cold\shard-02\out\`.

On the client machine (PowerShell):

```powershell
oxideswarm.exe shard `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --count 2 `
  --require-isolation fs `
  --input .\images:images `
  --input .\scripts\process_images.py:scripts/process_images.py `
  --output "out/*" `
  --output-dir .\out-cold `
  --json `
  --command python.exe -- `
  scripts/process_images.py --input-dir images --out-dir out --width 160 --height 120 --format webp
```

Because OxideSwarm deduplicates staged inputs by BLAKE3 digest ([design 0006](../design/0006-content-addressed-data-plane.md)), repeating the same `shard` command into `.\out-warm` skips uploading every already-cached blob (`sent 0 of 10 blobs (0 B), 10 already on the master`).

### 5. Catch corrupt inputs early with `--fail-fast`

Pass `--fail-fast` so `oxideswarm shard` sends `CancelTask` to remaining in-flight shards as soon as any shard fails on an unreadable image. In the script above, `Image.open(src)` followed by `im.verify()` raises `PIL.UnidentifiedImageError` with exit code `1`.

On the client machine (PowerShell), copy `images/` to `images_corrupt/`, overwrite `frame_01.png` with invalid bytes, and run with `--fail-fast`:

```powershell
Copy-Item -Recurse .\images .\images_corrupt
Set-Content -Path .\images_corrupt\frame_01.png -Value "NOT_A_VALID_PNG_IMAGE" -NoNewline

oxideswarm.exe shard `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --count 2 `
  --fail-fast `
  --require-isolation fs `
  --input .\images_corrupt:images `
  --input .\scripts\process_images.py:scripts/process_images.py `
  --output "out/*" `
  --output-dir .\out-bad `
  --json `
  --command python.exe -- `
  scripts/process_images.py --input-dir images --out-dir out --width 160 --height 120 --format webp
```

Expected failure details in the JSON summary (`exit 1`):

- `shard-02` reports `"status": "failed"`, `"exit_code": 1`, and `PIL.UnidentifiedImageError: cannot identify image file 'images\frame_01.png'` in `stderr`.
- Only the changed blobs upload (`sent 2 of 10 blobs`, `8 already on the master`).

When you stop Windows `--isolation fs` workers and no longer need AppContainer access on the Python folder, revoke the `oxideswarm.toolchain` capability SID grants on the worker host (PowerShell):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File windows\revoke-isolation-acls.ps1 -RemoveManifest
```

If an allowlisted directory already carried the capability SID before the worker created its current manifest, pass `-Paths "$env:LOCALAPPDATA\Programs\Python\Python313"` explicitly to `windows\revoke-isolation-acls.ps1`.

## Verify

On the client machine (PowerShell), confirm that all eight WebP thumbnails were collected from the cold sharded run and have the expected format and dimensions:

```powershell
python -c "import pathlib; from PIL import Image; files = sorted(pathlib.Path('out-cold').rglob('*.webp')); print('count:', len(files)); [print(p.parent.parent.name, p.name, Image.open(p).format, Image.open(p).size, p.stat().st_size) for p in files]"
```

Expected output (`count: 8`, four files under `shard-01` and four under `shard-02`):

```text
count: 8
shard-01 frame_00_160x120.webp WEBP (160, 120) <BYTES>
shard-01 frame_02_160x120.webp WEBP (160, 120) <BYTES>
shard-01 frame_04_160x120.webp WEBP (160, 120) <BYTES>
shard-01 frame_06_160x120.webp WEBP (160, 120) <BYTES>
shard-02 frame_01_160x120.webp WEBP (160, 120) <BYTES>
shard-02 frame_03_160x120.webp WEBP (160, 120) <BYTES>
shard-02 frame_05_160x120.webp WEBP (160, 120) <BYTES>
shard-02 frame_07_160x120.webp WEBP (160, 120) <BYTES>
```

### Recorded run

Run on 2026-12-04 UTC on a Windows 11 laptop using an isolated loopback cluster (ephemeral TCP and dashboard ports, `--discovery-port 0`, `--state-dir`, `--secret-file`, no `--insecure`) built from unmodified `origin/master` commit `688ecfeb` (`oxideswarm 0.4.7`):

| Field | Value |
|---|---|
| Host hardware and OS | Laptop with Intel Core i7-1355U, 16 GB RAM, Windows 11 Home x86_64 |
| Binary | `oxideswarm 0.4.7` (`688ecfeb`, debug build) |
| Python and Pillow on workers | CPython `3.13.3`, Pillow `12.1.0`, allowlisted via `--isolation-read-dir` |
| Workers | `img-w1` and `img-w2` (`--isolation fs --max-concurrency 2 --no-portal`, distinct private `--sandbox-base-dir`) |
| Input set | Eight synthetic `640x480` RGB PNGs (`frame_00.png` through `frame_07.png`) plus `scripts/process_images.py` |

| Scenario | Command focus | Client exit | Wall clock | Per-shard worker time | Blobs uploaded | Result |
|---|---|---|---|---|---|---|
| Single image smoke test | `submit --require-isolation fs --wait --json` (`frame_00.png`) | `0` | `27.568 s` | — | `2 of 2` (`4.5 KiB`), `0` cached | Verified `WEBP`, `(160, 120)`, `380 B` |
| Cold sharded batch (`--count 2`) | `shard --count 2 --require-isolation fs --json` (8 PNGs) | `0` | `36.506 s` | `shard-01` (`img-w2`): `36184 ms`; `shard-02` (`img-w1`): `36151 ms` | `8 of 10` (`14.2 KiB`), `2` cached | `machines: 2`; `8/8` WebPs (`284`–`406 B`) + 2 manifests (`889 B` each) |
| Warm sharded re-run (`--count 2`) | Same `shard --count 2` command into fresh `--output-dir` | `0` | `36.152 s` | `shard-01` (`img-w2`): `36022 ms`; `shard-02` (`img-w1`): `36043 ms` | `0 of 10` (`0 B`), `10` cached | `machines: 2`; `8/8` WebPs with identical BLAKE3 output digests |
| Corrupt image + `--fail-fast` | `shard --count 2 --fail-fast` (`frame_01.png` replaced with invalid bytes) | `1` | `37.365 s` | `shard-01` (`img-w2`): `37227 ms` (`exit 0`); `shard-02` (`img-w1`): `37224 ms` (`exit 1`) | `2 of 10` (`535 B`), `8` cached | `shard-02` failed cleanly with `PIL.UnidentifiedImageError: cannot identify image file 'images\frame_01.png'` |

After stopping both workers, `windows\revoke-isolation-acls.ps1` exited `0` on both worker ACL manifests and on the Python directory, and `icacls` confirmed zero remaining `oxideswarm.toolchain` capability SIDs on the Python installation.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `ModuleNotFoundError: No module named 'PIL'` | Pillow is not installed in the worker's Python environment, or `--isolation-read-dir` missed a virtual environment's `site-packages` | Install Pillow (`python -m pip install pillow`) on each target worker, or pass `--isolation-read-dir` for both the base Python folder and the virtual environment folder. |
| Windows AppContainer task fails to start `python.exe` with access denied or `program ... not found` | Per-user Python under `%LOCALAPPDATA%` is not allowlisted for AppContainer read/execute, or not on worker `PATH` | Restart the worker with `--isolation-read-dir "$env:LOCALAPPDATA\Programs\Python\Python313"` (exact version directory) and pass either `python.exe` (when on `PATH`) or the full interpreter path to `--command`. |
| `PIL.UnidentifiedImageError: cannot identify image file` | Input file is corrupt, truncated, or not a supported image format | Inspect the filename reported in the failing shard's `stderr` (with `--fail-fast` to stop remaining shards early), replace or remove the broken file, and re-run; unchanged files stay cached on the master. |
| All shards process every image instead of splitting the batch | Processing script ignored `OX_SHARD_INDEX` and `OX_SHARD_TOTAL` | Read `os.environ["OX_SHARD_INDEX"]` (1-based) and `os.environ["OX_SHARD_TOTAL"]` inside the script, or pass `--shell` if a wrapper expands `$OX_SHARD_INDEX` in shell syntax. |
| Worker refuses `%TEMP%\rusty_grid\sandboxes` at start-up | `%TEMP%` DACL grants access to another account or leftover SID (`ensure_private_dir`) | Pass `--sandbox-base-dir "$env:LOCALAPPDATA\OxideSwarm\sandboxes"`. See [gpu-workloads.md](gpu-workloads.md#troubleshooting). |
| `revoke-isolation-acls.ps1` exits `2` (`while another worker is running`) | An `oxideswarm worker` process is still running or a task lock file is still held | Stop all `oxideswarm worker` processes first, wait for them to exit, and re-run `windows\revoke-isolation-acls.ps1` (never pass `-Force` while a worker is active). |
