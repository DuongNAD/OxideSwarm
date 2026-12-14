# Transcode a directory of videos with ffmpeg

## Goal

Transcode one video with `oxideswarm submit` or fan a directory of videos across multiple workers with `oxideswarm shard`, routing tasks to machines tagged with `--tag ffmpeg` under `--isolation fs` and verifying the harvested outputs with `ffprobe`.

## Prerequisites

- **Every target worker must already have `ffmpeg` installed by its owner.** OxideSwarm stages video inputs via `--input` and never downloads encoders at runtime (`HOST_PROBED_TOOLS` probes `cargo`, `rustc`, `git`, and `python`, not `ffmpeg`, so you advertise `ffmpeg` with `--tag ffmpeg` and select those workers with `--require-tag ffmpeg`).
- An OxideSwarm `0.4.7` or later master and one or more workers authenticated with `--secret-file` (see [two-machine-cluster.md](two-machine-cluster.md) and [reference.md](../reference.md#complete-flag-reference); never use `--insecure`).
- `ffprobe` on the client machine to verify the transcoded outputs.
- **Isolation note (`--isolation fs`):**
  - On macOS Seatbelt (`crates/worker/src/isolation/macos.rs::profile`), default read rules allow `/opt/homebrew` and `/usr/local` while denying writes outside the task sandbox and denying reads of the owner's home directory, other sandboxes, and the blob cache. Software encoders (`libx264`, `libx265`, `libvpx-vp9`, `aac`) run directly under `--isolation fs` without `--isolation-read-dir`. Because Seatbelt denies arbitrary Mach lookups (`MACH_SERVICES` permits only `com.apple.MTLCompilerService`), hardware encoders that depend on VideoToolbox XPC services are not available inside `--isolation fs`.
  - On Linux Landlock (`crates/worker/src/isolation/linux.rs`), `/usr` and `/opt` are readable by default; if `ffmpeg` lives inside a user directory, pass `--isolation-read-dir` ([design 0074](../design/0074-external-runtime-allowlist-and-gpu-workloads.md)).
  - On Windows AppContainer (`crates/worker/src/isolation/windows/` — `mod.rs`, `toolchain.rs`), `C:\Program Files` and `C:\Windows\System32` are readable by default; if `ffmpeg.exe` lives in a user profile or standalone folder, pass `--isolation-read-dir` pointing to its directory.
- You can practice on a single macOS machine by setting `<MASTER_IP>` to `127.0.0.1` and starting the master (`--listen 127.0.0.1:8088 --discovery-port 0`) and two workers (each with `--no-portal`, its own `--name`, and its own mode-`700` `--sandbox-base-dir`).

## Steps

### 1. Start workers tagged with `ffmpeg` under `--isolation fs`

Start each worker that has `ffmpeg` installed with `--tag ffmpeg` and `--isolation fs`. Set `--max-concurrency` so the worker advertises a `slots:<n>` tag matching how many parallel transcode shards you want that machine to run ([reference.md](../reference.md#oxideswarm-worker-flags)).

On the first macOS worker machine (`mac-ffmpeg-1`, bash):

```bash
oxideswarm worker \
  --master <MASTER_IP>:8088 \
  --name mac-ffmpeg-1 \
  --tag ffmpeg \
  --isolation fs \
  --max-concurrency 2 \
  --sandbox-base-dir /tmp/oxideswarm-ffmpeg-1 \
  --secret-file ~/.oxideswarm/cluster.secret
```

On the second macOS worker machine (`mac-ffmpeg-2`, pass `--no-portal` if both workers share one host, bash):

```bash
oxideswarm worker \
  --master <MASTER_IP>:8088 \
  --name mac-ffmpeg-2 \
  --tag ffmpeg \
  --isolation fs \
  --max-concurrency 2 \
  --no-portal \
  --sandbox-base-dir /tmp/oxideswarm-ffmpeg-2 \
  --secret-file ~/.oxideswarm/cluster.secret
```

Check that both workers advertise `ffmpeg`, `iso:fs`, and `state:connected`.

On the client machine (bash):

```bash
oxideswarm workers \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --json
```

### 2. Prepare a sample directory of videos on the client

If you do not already have a folder of `.mp4` clips, generate four short synthetic test clips locally with `ffmpeg`.

On the client machine (bash):

```bash
mkdir -p ./videos
for i in 1 2 3 4; do
  freq=$((330 + i * 110))
  ffmpeg -hide_banner -loglevel error -y \
    -f lavfi -i testsrc2=size=320x240:rate=24:duration=2 \
    -f lavfi -i "sine=frequency=${freq}:duration=2" \
    -c:v libx264 -pix_fmt yuv420p -preset ultrafast \
    -c:a aac -shortest "videos/clip-0${i}.mp4"
done
```

### 3. Transcode one video with `oxideswarm submit` (direct exec, no shell)

For a single file, pass `ffmpeg` directly after `--` so arguments go straight to `execve` without shell expansion. Stage the clip with `--input` and harvest the transcoded file with `--output` and `--output-dir`.

On the client machine (bash):

```bash
oxideswarm submit \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --require-tag ffmpeg \
  --require-isolation fs \
  --timeout-secs 60 \
  --wait \
  --input ./videos/clip-01.mp4:clip-01.mp4 \
  --output clip-01-160p.mp4 \
  --output-dir ./out-single \
  -- \
  ffmpeg -hide_banner -loglevel error -y \
    -i clip-01.mp4 -vf scale=160:120 \
    -c:v libx264 -pix_fmt yuv420p -preset ultrafast \
    -c:a aac clip-01-160p.mp4
```

### 4. Transcode a directory of videos in parallel with `oxideswarm shard`

Use `oxideswarm shard --count <N>` ([sharded-runs.md](sharded-runs.md), `crates/cli/src/shard.rs`) to spread the directory across `<N>` shards. Each shard receives the staged `videos/` tree as content-addressed input blobs and uses `OX_SHARD_INDEX` (`1..=N`) and `OX_SHARD_TOTAL` (`N`) to pick its slice of clips. Harvested files are written under `./out-shard/shard-01/`, `./out-shard/shard-02/`, and so on so shards never overwrite one another.

On the client machine (bash):

```bash
oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --count 2 \
  --require-tag ffmpeg \
  --require-isolation fs \
  --timeout-secs 60 \
  --input ./videos:videos \
  --output "out/*" \
  --output-dir ./out-shard \
  --shell -- 'set -e
mkdir -p out
idx=0
for f in videos/*.mp4; do
  [ -f "$f" ] || continue
  shard=$(( (idx % OX_SHARD_TOTAL) + 1 ))
  idx=$((idx + 1))
  if [ "$shard" -eq "$OX_SHARD_INDEX" ]; then
    base=$(basename "$f" .mp4)
    ffmpeg -hide_banner -loglevel error -y -i "$f" \
      -vf scale=160:120 -c:v libx264 -pix_fmt yuv420p -preset ultrafast \
      -c:a aac "out/${base}-160p.mp4"
    echo "shard=${OX_SHARD_INDEX}/${OX_SHARD_TOTAL} transcoded ${base}.mp4"
  fi
done'
```

Re-running the same `oxideswarm shard` command after changing output settings reuses the content-addressed video blobs already stored on the master (`sent 0 of 5 blobs (0 B), 5 already on the master`).

### 5. Stop sibling shards early on corrupt input with `--fail-fast`

Add `--fail-fast` with `set -e` in the shard script so that if one input clip is corrupt and `ffmpeg` exits non-zero, `oxideswarm shard` cancels sibling shards instead of waiting for the rest of the batch.

On the client machine (bash):

```bash
oxideswarm shard \
  --master <MASTER_IP>:8088 \
  --secret-file ~/.oxideswarm/cluster.secret \
  --count 2 \
  --fail-fast \
  --require-tag ffmpeg \
  --require-isolation fs \
  --timeout-secs 30 \
  --input ./videos:videos \
  --output "out/*" \
  --output-dir ./out-shard-checked \
  --shell -- 'set -e
mkdir -p out
idx=0
for f in videos/*.mp4; do
  [ -f "$f" ] || continue
  shard=$(( (idx % OX_SHARD_TOTAL) + 1 ))
  idx=$((idx + 1))
  if [ "$shard" -eq "$OX_SHARD_INDEX" ]; then
    base=$(basename "$f" .mp4)
    ffmpeg -hide_banner -loglevel error -y -i "$f" \
      -vf scale=160:120 -c:v libx264 -pix_fmt yuv420p -preset ultrafast \
      -c:a aac "out/${base}-160p.mp4"
  fi
done'
```

## Verify

Inspect the harvested outputs from Step 3 and Step 4 with `ffprobe` to confirm codec, dimensions, and duration for every clip.

On the client machine (bash):

```bash
for f in ./out-single/clip-01-160p.mp4 ./out-shard/shard-*/out/*.mp4; do
  printf '%s -> ' "$f"
  ffprobe -v error -select_streams v:0 \
    -show_entries stream=codec_name,width,height,duration \
    -of compact=p=0 "$f"
done
```

Expected output (five verified `160x120` H.264 clips of `2.000000 s` each):

```text
./out-single/clip-01-160p.mp4 -> codec_name=h264|width=160|height=120|duration=2.000000
./out-shard/shard-01/out/clip-01-160p.mp4 -> codec_name=h264|width=160|height=120|duration=2.000000
./out-shard/shard-01/out/clip-03-160p.mp4 -> codec_name=h264|width=160|height=120|duration=2.000000
./out-shard/shard-02/out/clip-02-160p.mp4 -> codec_name=h264|width=160|height=120|duration=2.000000
./out-shard/shard-02/out/clip-04-160p.mp4 -> codec_name=h264|width=160|height=120|duration=2.000000
```

### Recorded run

Run on `2026-12-04` between `18:22:46` and `18:22:49 UTC` on macOS Apple Silicon using an isolated loopback cluster (`127.0.0.1:18288`, dashboard port `18280`, `--discovery-port 0`, `--state-dir`, `--secret-file`, private `HOME`, no `--insecure`):

| Field | Value |
|---|---|
| Host hardware and OS | MacBook Air, Apple M5 (10 CPU cores, 32 GB RAM), macOS `27.2.1` (`aarch64`) |
| Release / binary | `rusty-grid 0.4.7` (binary built from `origin/master` `10e5cd8e5459`, docs at `8f3d6051`) |
| Media tools | Homebrew `ffmpeg 8.1.2` and `ffprobe 8.1.2` (`/opt/homebrew/bin/ffmpeg`), no `--isolation-read-dir` needed under macOS Seatbelt |
| Workers | `mac-ffmpeg-1` and `mac-ffmpeg-2` (`--tag ffmpeg --isolation fs --max-concurrency 2 --no-portal`, separate mode-`700` `--sandbox-base-dir`) |
| Test inputs | 4 synthetic 2 s `320x240` H.264/AAC clips (`clip-01.mp4` to `clip-04.mp4`, `200,629`–`200,710 B`, `783.9 KiB` total) |

| Scenario | Command focus | Client exit | Wall clock | Worker time | Result |
|---|---|---|---|---|---|
| Single clip `submit` (direct exec) | `--require-tag ffmpeg --require-isolation fs --input ... --output clip-01-160p.mp4` | `0` | `0.129 s` | `54 ms` (`mac-ffmpeg-1`) | Sent `1 of 1` blobs (`195.9 KiB`); harvested `clip-01-160p.mp4` (`89,753 B`, `blake3: eedff4202c61`, `ffprobe`: `h264`, `160x120`, `2.000000 s`) |
| Sharded directory cold (`shard --count 2`) | `--input ./videos:videos --output "out/*"` | `0` | `0.241 s` (`0.233 s` waited) | `104 ms` (`mac-ffmpeg-1`) + `103 ms` (`mac-ffmpeg-2`) = `207 ms` | Sent `4 of 5` blobs (`588.2 KiB`, `1` already on master from Test 1); 2 machines; all 4 outputs `89,739`–`89,769 B`, `ffprobe` verified (`h264`, `160x120`, `2.000000 s`) |
| Sharded directory warm (`shard --count 2`) | Same command re-run on warm master cache | `0` | `0.160 s` (`0.152 s` waited) | `101 ms` + `101 ms` = `202 ms` | `sent 0 of 5 blobs (0 B), 5 already on the master`; 2 machines; wall clock (`0.152 s`) below task-time sum (`0.202 s`) |
| Corrupt input `submit` | 19-byte invalid `corrupt.mp4` | `183` | `0.072 s` | `30 ms` (`mac-ffmpeg-1`) | Failed cleanly with `ffmpeg` stderr `moov atom not found` / `Invalid data found when processing input` |
| Corrupt input `shard --fail-fast` | `clip-02.mp4` replaced with 19 invalid bytes (`set -e`) | `183` | `0.107 s` (`0.099 s` waited) | `40 ms` (`mac-ffmpeg-2`, exit `183`) | Sent `1 of 5` blobs (`266 B`, `4` cached); `shard-02` failed (`exit 183`) and `shard-01` cancelled cleanly (`cancelled by client`) |

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `oxideswarm shard` fails fast with no matching workers | No connected worker advertises both `ffmpeg` and `iso:fs` | Run `oxideswarm workers --json` and verify `--tag ffmpeg` and `--isolation fs` on the worker command line. |
| `ffmpeg: command not found` or `program 'ffmpeg' was not found in PATH` | `ffmpeg` is not installed on the worker host or its directory is missing from the worker's `PATH` | Install `ffmpeg` on the worker machine (for example via Homebrew on macOS or the OS package manager on Linux) and restart the worker with that directory on `PATH`. |
| Permission denied executing `ffmpeg` under `--isolation fs` | `ffmpeg` is installed inside a user home directory (macOS/Linux) or outside `C:\Program Files` (Windows) | Restart the worker with `--isolation-read-dir <FFMPEG_DIR>` pointing to the exact directory that holds `ffmpeg` and its shared libraries ([design 0074](../design/0074-external-runtime-allowlist-and-gpu-workloads.md)). |
| Hardware encoder (`h264_videotoolbox`) fails inside `--isolation fs` on macOS | macOS Seatbelt denies non-allowlisted Mach/XPC lookups (`crates/worker/src/isolation/macos.rs::MACH_SERVICES`) | Use a software encoder (`libx264`, `libx265`, `libvpx-vp9`) inside `--isolation fs`. |
| Large video directory hits input size or timeout limits | Raw media exceeds the default input blob limit or `--timeout-secs` is too tight for long encodes | Raise `--timeout-secs` (and `--wait-secs` if needed) to cover upload plus transcode time, or split large folders into per-clip `submit` jobs. |
| Worker refuses `--sandbox-base-dir` at start-up (`BaseDirUnsafe`) | The sandbox base directory is group- or world-writable (`0755` instead of `0700`) | Run `chmod 700 <SANDBOX_BASE_DIR>` (or remove foreign ACEs on Windows) before starting the worker ([design 0021](../design/0021-private-default-sandbox-base.md)). |
