# Render Blender frames across workers

## Goal

Render single frames and sharded multi-frame animations of a Blender scene on GPU workers under `--isolation fs`, reserving VRAM with `--vram-mb`, selecting workers by user tag (`--require-tag blender`), collecting PNG frames into `--output-dir`, and stopping bad batches early with `oxideswarm shard --fail-fast` (`ADOPT-4`, [design 0059](../design/0059-first-users.md)).

## Prerequisites

- **Blender installed on each render worker.** OxideSwarm stages your `.blend` scene and render script with `--input`, never a Blender binary, and tasks never download software at runtime. On Windows, a standard installation under `C:\Program Files\Blender Foundation\Blender <VERSION>\blender.exe` is already readable by `--isolation fs` AppContainer tasks without `--isolation-read-dir`; if Blender lives inside a user directory (such as `%LOCALAPPDATA%` or `$HOME`), pass `--isolation-read-dir <BLENDER_DIR>` on `oxideswarm worker` ([design 0074](../design/0074-external-runtime-allowlist-and-gpu-workloads.md)).
- An OxideSwarm `0.4.7` or later master and at least one GPU worker built with `--features gpu-wgpu` (`cargo build --release --locked -p rusty_grid_cli --bin oxideswarm --features gpu-wgpu`; see [reference.md](../reference.md#build-from-source)), authenticated with `--secret-file` (see [two-machine-cluster.md](two-machine-cluster.md); never use `--insecure`).
- Host GPU drivers supporting Cycles (`OPTIX`, `CUDA`, `METAL`, `HIP`, or `ONEAPI`) on each render worker. For general GPU runtime allowlisting, see [gpu-workloads.md](gpu-workloads.md).
- You can test everything on a single Windows workstation by setting `<MASTER_IP>` to `127.0.0.1` and running the master (`--listen 127.0.0.1:8088`), two workers (each with `--no-portal`, its own `--name`, and its own `--sandbox-base-dir`), and client commands from separate terminals.

## Steps

### 1. Start GPU workers with the `blender` tag and `fs` isolation

Start each render worker with `--gpu`, `--tag blender`, `--isolation fs` ([design 0033](../design/0033-os-level-task-isolation.md)), `--max-concurrency 1` (one Blender render per GPU at a time), and `--secret-file` (see [reference.md](../reference.md#oxideswarm-worker-flags)). On Windows, `usable_gpu_memory_mb` (`crates/worker/src/gpu.rs`) queries live WDDM local video memory via DXGI `IDXGIAdapter3::QueryVideoMemoryInfo` (`crates/worker/src/wgpu_engine.rs`) and advertises `opt:usable-vram-mb=<MB>` automatically; on machines where `%TEMP%` carries foreign ACEs (`ensure_private_dir`), pass `--sandbox-base-dir` under `$env:LOCALAPPDATA\OxideSwarm\sandboxes\` (for example `$env:LOCALAPPDATA\OxideSwarm\sandboxes\blender-a`).

On the first Windows GPU worker machine (PowerShell):

```powershell
oxideswarm.exe worker `
  --master <MASTER_IP>:8088 `
  --name win-blender-a `
  --tag blender `
  --gpu `
  --max-concurrency 1 `
  --isolation fs `
  --sandbox-base-dir "$env:LOCALAPPDATA\OxideSwarm\sandboxes\blender-a" `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret"
```

On a second Windows GPU worker machine (add `--no-portal` and a separate `--sandbox-base-dir` if two workers share one host, PowerShell):

```powershell
oxideswarm.exe worker `
  --master <MASTER_IP>:8088 `
  --name win-blender-b `
  --tag blender `
  --gpu `
  --max-concurrency 1 `
  --isolation fs `
  --no-portal `
  --sandbox-base-dir "$env:LOCALAPPDATA\OxideSwarm\sandboxes\blender-b" `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret"
```

### 2. Verify advertised GPU, VRAM, isolation, and tag

On the client machine (PowerShell):

```powershell
oxideswarm.exe workers `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --json
```

Expected: each worker reports `"has_gpu": true`, its `gpu_device_name`, a positive `vram_mb`, and `"os:windows"`, `"iso:fs"`, `"slots:1"`, `"blender"`, and `"state:connected"` in `tags`.

### 3. Prepare a scene and a sharded render script on the client

Bring your own `.blend` file, or generate a small 6-frame test animation locally using Blender's built-in Python (no external assets required).

On the client machine (create `make_scene.py`):

```python
import math
import sys
import bpy

out_path = sys.argv[sys.argv.index("--") + 1]

bpy.ops.wm.read_factory_settings(use_empty=True)
scene = bpy.context.scene
scene.render.engine = "CYCLES"
scene.cycles.samples = 16
scene.cycles.use_denoising = False
scene.render.resolution_x = 320
scene.render.resolution_y = 240
scene.render.image_settings.file_format = "PNG"
scene.frame_start = 1
scene.frame_end = 6

cam_data = bpy.data.cameras.new("Camera")
cam = bpy.data.objects.new("Camera", cam_data)
scene.collection.objects.link(cam)
cam.location = (4.0, -4.0, 3.0)
cam.rotation_euler = (math.radians(63.0), 0.0, math.radians(45.0))
scene.camera = cam

light_data = bpy.data.lights.new("Key", type="AREA")
light_data.energy = 300.0
light = bpy.data.objects.new("Key", light_data)
scene.collection.objects.link(light)
light.location = (3.0, -2.0, 4.5)

bpy.ops.mesh.primitive_plane_add(size=10.0, location=(0.0, 0.0, -1.0))
bpy.ops.mesh.primitive_cube_add(size=1.6, location=(0.0, 0.0, 0.0))
cube = bpy.context.active_object

for f in range(1, 7):
    scene.frame_set(f)
    cube.rotation_euler = (0.0, math.radians((f - 1) * 15.0), math.radians((f - 1) * 30.0))
    cube.keyframe_insert(data_path="rotation_euler", frame=f)

bpy.ops.wm.save_as_mainfile(filepath=out_path)
```

On the client machine (PowerShell, run Blender locally once to build `scene.blend`):

```powershell
& "C:\Program Files\Blender Foundation\Blender 4.5\blender.exe" `
  -b --factory-startup --python .\make_scene.py -- .\scene.blend
```

Next, create `render_shard.py` on the client. `oxideswarm shard --count <N>` injects 1-based `OX_SHARD_INDEX` (`1..=N`) and `OX_SHARD_TOTAL` (`N`) into every shard task (`crates/cli/src/cli_app/shard.rs`, [design 0103](../design/0103-ax2-sharded-runs.md)). Strided modulo partitioning assigns frames evenly across shards and keeps Cycles initialized across multiple frames in one Blender process instead of paying shader startup per frame.

On the client machine (create `render_shard.py`):

```python
import os
import sys
import time
import bpy

start_frame = int(os.environ.get("FRAME_START", "1"))
end_frame = int(os.environ.get("FRAME_END", "6"))
device_pref = os.environ.get("CYCLES_DEVICE", "OPTIX").upper()
shard_idx = int(os.environ.get("OX_SHARD_INDEX", "1"))
shard_total = int(os.environ.get("OX_SHARD_TOTAL", "1"))

scene = bpy.context.scene
scene.render.engine = "CYCLES"

if device_pref in ("OPTIX", "CUDA", "METAL", "HIP", "ONEAPI"):
    prefs = bpy.context.preferences.addons["cycles"].preferences
    prefs.compute_device_type = device_pref
    prefs.get_devices()
    enabled = []
    for dev in prefs.devices:
        dev.use = dev.type == device_pref
        if dev.use:
            enabled.append(dev.name)
    if not enabled:
        print(f"Requested {device_pref} device not found", file=sys.stderr)
        sys.exit(3)
    scene.cycles.device = "GPU"
    used_device = f"{device_pref}({','.join(enabled)})"
else:
    scene.cycles.device = "CPU"
    used_device = "CPU"

out_dir = os.path.abspath("renders")
os.makedirs(out_dir, exist_ok=True)
scene.render.image_settings.file_format = "PNG"

frames = [
    f for f in range(start_frame, end_frame + 1)
    if (f - start_frame) % shard_total == (shard_idx - 1)
]
print(f"SHARD {shard_idx}/{shard_total} device={used_device} frames={frames}")
for f in frames:
    scene.frame_set(f)
    scene.render.filepath = os.path.join(out_dir, f"frame_{f:04d}.png")
    t0 = time.monotonic()
    bpy.ops.render.render(write_still=True)
    print(f"RENDERED frame={f} elapsed={time.monotonic() - t0:.3f}s")
```

### 4. Render a single frame with `submit`

Start with a one-frame check using `--gpu`, `--vram-mb 2048`, `--require-tag blender`, `--require-isolation fs`, `--input`, and `--output` (`--output` implies `--wait`; see [reference.md](../reference.md#oxideswarm-submit-flags)). `prepare_inputs` and `upload_inputs` (`crates/cli/src/blobs.rs`) upload `scene.blend` once to the master blob store and skip re-uploading unchanged blobs on later frames.

On the client machine (PowerShell):

```powershell
oxideswarm.exe submit `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --os windows `
  --gpu `
  --vram-mb 2048 `
  --require-tag blender `
  --require-isolation fs `
  --input .\scene.blend:scene.blend `
  --output "renders/frame_*.png" `
  --output-dir .\out-single `
  -- "C:\Program Files\Blender Foundation\Blender 4.5\blender.exe" `
     -b scene.blend -E CYCLES -o //renders/frame_#### -F PNG -f 1 `
     -- --cycles-device OPTIX
```

Pass `--cycles-device CUDA` (or `METAL` on macOS workers) if OptiX is not available on your driver.

### 5. Fan out an animation across workers with `oxideswarm shard`

Use `oxideswarm shard --count 2` to split frames `1..6` across two workers (`shard-01` renders `[1, 3, 5]` and `shard-02` renders `[2, 4, 6]`). Each shard runs inside its own AppContainer sandbox (`crates/worker/src/isolation/windows/mod.rs`), writes `renders/frame_####.png`, and returns its PNGs under `.\out-shard\<shard_slug>\renders\` ([sharded-runs.md](sharded-runs.md), [reference.md](../reference.md#command-line-reference)).

On the client machine (PowerShell):

```powershell
oxideswarm.exe shard `
  --master <MASTER_IP>:8088 `
  --secret-file "$env:USERPROFILE\.oxideswarm\cluster.secret" `
  --count 2 `
  --os windows `
  --gpu `
  --vram-mb 2048 `
  --require-tag blender `
  --require-isolation fs `
  --env FRAME_START=1 `
  --env FRAME_END=6 `
  --env CYCLES_DEVICE=OPTIX `
  --input .\scene.blend:scene.blend `
  --input .\render_shard.py:render_shard.py `
  --output "renders/frame_*.png" `
  --output-dir .\out-shard `
  -- "C:\Program Files\Blender Foundation\Blender 4.5\blender.exe" `
     -b scene.blend --python render_shard.py
```

Add `--fail-fast` when rendering a long batch so any shard that exits non-zero (for example, a missing GPU device or bad script) cancels the remaining in-flight shards via `CancelTask` immediately. Like `submit`, non-zero Blender exit codes are execution failures (`RetryPolicy::retry_on_execution_failure = false` in `crates/master/src/queue.rs`) and fail immediately without consuming `--max-retries`.

## Verify

On the client machine (PowerShell), confirm that all `6` frames landed under `.\out-shard`, carry valid PNG headers, and have distinct SHA-256 digests:

```powershell
$pngs = Get-ChildItem -Path .\out-shard -Recurse -Filter "frame_*.png" | Sort-Object Name
$pngs | Select-Object Name, Length, FullName
$hashes = $pngs | Get-FileHash -Algorithm SHA256
$hashes | Format-Table Hash, Path -AutoSize
"Count=$($pngs.Count) UniqueHashes=$(($hashes.Hash | Select-Object -Unique).Count)"
```

Expected: `oxideswarm shard` exits `0`, prints `Tasks: 2 finished, 0 failed, on 2 machines`, and verification prints `Count=6 UniqueHashes=6`.

### Recorded run

Run on `2026-12-04` (`19:47 UTC`) on a Windows 11 desktop PC using an isolated loopback cluster (`127.0.0.1:18380` grid port, `127.0.0.1:18381` dashboard port, `--discovery-port 0`, `--state-dir`, `--blob-dir`, `--secret-file`, private NTFS `OXIDESWARM_HOME` and sandbox directories, no `--insecure`) built from `origin/master` commit `45bea033fe19` (`rusty-grid 0.4.7`, `--features gpu-wgpu`):

| Field | Value |
|---|---|
| Host hardware and OS | Desktop PC, 14P/20L CPU, 48 GB RAM, NVIDIA GeForce RTX 5060 Ti (16 GB), Windows 11 Pro x86_64 |
| Release / binary | `rusty-grid 0.4.7` (`45bea033fe19`, built with `--features gpu-wgpu`) |
| Renderer | Blender `4.5.4 LTS` (`C:\Program Files\Blender Foundation\Blender 4.5\blender.exe`, zero `--isolation-read-dir` needed) |
| Workers | Two local Windows workers (`win-blender-a`, `win-blender-b`) with `--tag blender --gpu --max-concurrency 1 --isolation fs --no-portal`; both advertised `has_gpu: true`, `NVIDIA GeForce RTX 5060 Ti`, live DXGI `vram_mb: 15083` (`budget 15282 MiB, in use 199 MiB`), `iso:fs`, `slots:1` |
| Scene input | `scene.blend` (`425,437` B, 6 animated frames, 320x240 PNG, Cycles 16 samples) and `render_shard.py` |

| Scenario | Command focus | Client exit | Wall clock | Render / task detail | Result |
|---|---|---|---|---|---|
| Single frame (Cycles OptiX) | `submit --gpu --vram-mb 2048 --cycles-device OPTIX -f 1` | `0` | `9.438 s` | Blender `8.67 s` (`Saving: 0.12 s`) | `renders\frame_0001.png` (`320x240`, `129,381` B, valid PNG) |
| Single frame (Cycles CUDA) | `submit --gpu --vram-mb 2048 --cycles-device CUDA -f 1` | `0` | `7.781 s` | Blender `7.10 s` (`Saving: 0.09 s`) | `renders\frame_0001.png` (`320x240`, `129,400` B, valid PNG) |
| Warm single frame (CUDA, frame 2) | Identical `scene.blend` input with `-f 2` | `0` | `7.109 s` | Blender `6.45 s` (`Saving: 0.08 s`) | `renders\frame_0002.png` saved cleanly |
| Sharded 6-frame animation (`OPTIX`) | `shard --count 2 --gpu --vram-mb 2048` (`FRAME_START=1..6`) | `0` | `15.641 s` | `Waited: 15.565 s`, `Sum of task times: 30.871 s`, `2` workers (`shard-01` frames `[1,3,5]`, `shard-02` frames `[2,4,6]`; warm frame 6 took `0.58 s`) | `6/6` valid `320x240` PNGs collected under `shard-01` and `shard-02`, `6/6` distinct SHA-256 digests |
| Sharded `--fail-fast` cancellation | `shard --count 2 --fail-fast` with injected exit `2` on shard 2 | `2` | `0.625 s` | `sent 0 of 2 blobs (0 B), 2 already on the master`; `shard-02` failed (`504 ms`), `shard-01` cancelled immediately | Both shards ended cleanly without waiting for render |
| Missing scene file failure | `submit --max-retries 2 --wait` on `missing.blend` | `1` | `0.641 s` | `495 ms`, `Error: Cannot read file "...missing.blend"` | Failed on attempt 1 without consuming `--max-retries` |

After stopping the workers, `windows\revoke-isolation-acls.ps1` revoked the recorded `oxideswarm.toolchain` ACL entries from the test sandbox paths cleanly.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| Worker refuses Blender executable outside sandbox/toolchain under `--isolation fs` | Blender is installed inside a user profile directory (such as `%LOCALAPPDATA%` or `$HOME`) rather than `C:\Program Files` | Restart the worker with `--isolation-read-dir "<BLENDER_DIR>"` pointing to the Blender installation directory ([gpu-workloads.md](gpu-workloads.md#troubleshooting)). |
| Task stays queued or fails as unfulfillable when `--gpu --vram-mb` is set | No connected worker advertises `has_gpu: true`, `iso:fs`, tag `blender`, and enough free `vram_mb` | Run `oxideswarm workers --json`; confirm the binary was built with `--features gpu-wgpu` or pass `--vram-mb <MB>` on the worker start command. |
| `render_shard.py` exits `3` (`Requested OPTIX device not found`) | Worker GPU driver does not expose OptiX (for example non-RTX GPUs, AMD, or Apple Silicon) | Set `--env CYCLES_DEVICE=CUDA` (NVIDIA), `METAL` (macOS), `HIP` (AMD), or `CPU`. |
| First frame in a task takes 6–8 s while later frames take under 1 s | Cycles initializes the OptiX/CUDA device and compiles/loads kernels once per Blender process inside each fresh sandbox | Use `oxideswarm shard` so each worker renders a multi-frame slice inside one Blender process instead of one `submit` per frame. |
| `--output "renders/frame_*.png"` collects zero files | Blender wrote outside the sandbox or used backslashes in `--output` | Write relative to the task sandbox (`//renders/frame_####` or `os.path.abspath("renders")`) and use forward slashes in `--output`. |
| Default `%TEMP%\rusty_grid\sandboxes` is refused at worker start-up | `%TEMP%` or an ancestor grants rights to another account or leftover SID (`ensure_private_dir`) | Pass `--sandbox-base-dir` pointing to a private NTFS directory; see [gpu-workloads.md](gpu-workloads.md#troubleshooting). |
