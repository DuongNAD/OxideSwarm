# 0023: Generative 3D and Auto-Rigging Subsystem

Status: Implemented (`DOC-5` shipped; `3D-2` and `3D-3` later implemented in PR `#414` via designs `0105` and `0106`; neural 3D model in `3D-1` remains `Planned`)
Created: 2026-11-04    Updated: 2026-12-05

## Summary

Documents the local 3D mesh generation (`TaskSpec::Generative3D`, `crates/worker/src/gen3d`,
`engines/generative_3d/entrypoint.py`) and skeletal auto-rigging (`TaskSpec::AutoRig`,
`crates/worker/src/autorig`, `engines/autorig/blender_rig.py`) subsystem, its current boundaries
(`3D-1`, `3D-2`, `3D-3`), and updates the macOS, Windows, and Android Termux worker installers to
deploy `engines/` and set `OXIDESWARM_GEN3D_SCRIPT` when `entrypoint.py` is present.

## Context

OxideSwarm includes two 3D asset pipeline task variants in `crates/core/src/task.rs`:
- `TaskSpec::Generative3D(Generative3DSpec)` (`submit --type 3d` or `submit --prompt <TEXT>` /
  `--image <PATH>`), executed by `TaskRunner::execute_generative_3d_workload` in
  `crates/worker/src/runner.rs`.
- `TaskSpec::AutoRig(AutoRigSpec)` (`submit --type autorig` or `submit --input-mesh <PATH>`),
  executed by `TaskRunner::execute_auto_rig_workload` in `crates/worker/src/runner.rs`.

Before this change (`DOC-5` in `docs/BACKLOG.md`):
1. While `docs/design/0015-engine-names-and-cpu-fallback.md` and
   `docs/design/0017-honest-3d-sdf-fallback.md` recorded specific fixes to engine validation and
   honest TripoSR stub failure, there was no design record or architecture section in `README.md` or
   `CLAUDE.md` covering the end-to-end 3D and auto-rigging subsystem (`crates/worker/src/gen3d`,
   `crates/worker/src/autorig`, `engines/`).
2. `crates/worker/src/gen3d/runner.rs` (`resolve_entrypoint_script`) resolves
   `engines/generative_3d/entrypoint.py` via `OXIDESWARM_GEN3D_SCRIPT` first and then relative to
   the worker's current working directory (`engines/generative_3d/entrypoint.py`,
   `../engines/generative_3d/entrypoint.py`, `../../engines/generative_3d/entrypoint.py`), but none
   of the background service installers (`packaging/macos/install_mac_daemon.sh`,
   `packaging/windows/install_windows_service.ps1`,
   `packaging/android/termux/install_termux_daemon.sh`) copied `engines/` or configured
   `OXIDESWARM_GEN3D_SCRIPT`.

## Goals

- **G1:** Document the architecture, wire specifications, execution tiers, environment variables,
  and current limits (`3D-1`, `3D-2`, `3D-3`) of `TaskSpec::Generative3D` and `TaskSpec::AutoRig` in
  a design record (`0023`), `README.md`, and `CLAUDE.md`.
- **G2:** Update the macOS, Windows, and Android Termux worker installers so installed background
  workers have `engines/` deployed in their working/install directory and `OXIDESWARM_GEN3D_SCRIPT`
  configured when `entrypoint.py` exists after deployment.

## Non-goals

- Implementing a neural 3D model in `engines/generative_3d/entrypoint.py` (`3D-1` is a stub).
- Changing the wire format or fixing `3D-2` (VRAM and Blender scheduler routing) or `3D-3`
  (AutoRig preset/OBJ/timeout/fallback gaps) in `DOC-5` itself; both were later implemented in
  PR `#414` ([design 0105](0105-3d2-vram-blender-routing.md), [design 0106](0106-3d3-honest-autorig-options.md)).

## Design

### D1 Generative 3D pipeline (`TaskSpec::Generative3D`, `crates/worker/src/gen3d`)

`Generative3DSpec` (`crates/core/src/task.rs`) carries:
- `prompt: Option<String>` — natural-language prompt (`submit --prompt <TEXT>`).
- `image_data: Option<Bytes>` — raw PNG/JPEG/WebP image bytes (`submit --image <PATH>`).
- `quality: String` — `"fast"`, `"standard"` (default), or `"high"` (`submit --quality`).
- `engine_preference: Option<String>` — `"auto"` (default), `"sdf"`, `"triposr"`, or `"trellis"`
  (`submit --engine`, parsed by `Generative3DSpec::try_engine` into `Engine3D`).
- `export_texture: bool` — whether to bake a PBR albedo PNG texture into the `.glb` (`true` by
  default; disabled with `submit --no-export-texture`).

Client-side validation (`crates/cli/src/cli_app.rs`, designs `0015` and `0017`) rejects unknown
`--engine` names, rejects `--engine trellis`, and rejects `--image` when the effective engine is
`sdf` or `auto` before connecting to the master.

On the worker, `TaskRunner::execute_generative_3d_workload` (`crates/worker/src/runner.rs`)
routes by `Engine3D`:
1. **Tier 0 — Pure-Rust Procedural SDF (`Engine3D::Sdf` and `Engine3D::Auto`):**
   - Runs in-process on CPU via `generate_procedural_3d_with_progress`
     (`crates/worker/src/gen3d/mod.rs`) without requiring a GPU (`requires_gpu = false`).
   - `sdf::resolve_preset` (`crates/worker/src/gen3d/sdf.rs`) maps prompt keywords to one
     of four analytical SDF presets: `SdfPreset::RobotTorso` (`robot`, `mech`, `droid`, `cyber`,
     `armor`), `SdfPreset::StylizedCharacter` (`chibi`, `cute`, `mascot`, `creature`, `stylized`),
     `SdfPreset::TestOrb` (`orb`, `sphere`, `math`, `test`), or `SdfPreset::HumanoidDummy`
     (default).
   - `marching_cubes::extract_isosurface` samples a $32^3$ (`fast`), $48^3$ (`standard`), or
     $64^3$ (`high`) grid (`crates/worker/src/gen3d/mod.rs`).
   - `manifold::repair_manifold_mesh` deduplicates vertices, removes degenerate faces, and computes
     area-weighted normals; `uv::MultiChartBoxUnwrapper` unwraps non-overlapping UV charts (`512`,
     `1024`, or `2048` px); `bake::bake_texture_atlas` rasterizes a procedural PBR albedo PNG when
     `export_texture` is `true`; and `gltf_pack::pack_glb` serializes a binary glTF 2.0 (`.glb`)
     container returned in `TaskResult::asset_bytes` with `device_name = Some("Procedural-SDF-PureRust")`.
   - Emits four `WorkerMessage::Checkpoint` stages (`0.25` `sdf_geometry`, `0.50` `manifold_uv`,
     `0.75` `texture_baking`, `1.00` `gltf_pack`).
2. **Tier 1 — Python Subprocess Stub (`Engine3D::TripoSr`, `3D-1`):**
   - Resolves Python via `gen3d::runner::resolve_python_runtime`
     (`crates/worker/src/gen3d/runner.rs`: `OXIDESWARM_PYTHON` -> `RUSTY_GRID_PYTHON` ->
     workspace `.venv` -> `python` / `python3` on `PATH`, using `std::path::absolute` so venv
     symlinks keep their `sys.prefix`) and the script via `resolve_entrypoint_script`
     (`OXIDESWARM_GEN3D_SCRIPT` -> `engines/generative_3d/entrypoint.py` in `.`, `..`, `../..`).
   - Runs `engines/generative_3d/entrypoint.py` inside a per-task `Sandbox` under
     `execute_process_supervised` with `HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1`.
   - `engines/generative_3d/entrypoint.py` is a stub (`3D-1`, `Planned` for a real model, stayed
     with the SDF tier under decision D3 / design `0017`): it contains no model code and calls
     `sys.exit(1)` unconditionally after writing
     `"TripoSR model not available: local AI 3D model checkpoint is not installed"` to `stderr`.
3. **`Engine3D::Trellis`:**
   - Refused immediately with exit code `1` (`"Trellis 3D neural engine is not supported; use sdf or triposr"`).

### D2 Automated rigging and animation pipeline (`TaskSpec::AutoRig`, `crates/worker/src/autorig`)

`AutoRigSpec` (`crates/core/src/task.rs`) carries:
- `input_mesh: Bytes` — raw `.glb`/`.gltf` or `.obj` mesh bytes (`submit --input-mesh <PATH>`).
- `rig_preset: String` — `"biped"` (default, 15 joints), `"quadruped"` (19 joints), or `"generic"`
  (5 axial joints), validated upfront in `TaskSpec::validate()` and implemented across both the
  built-in rigger and `engines/autorig/blender_rig.py` (`3D-3`, [design 0106](0106-3d3-honest-autorig-options.md)).
- `embed_animations: Vec<String>` — procedural clip names (`submit --embed-animations`, validated
  set `idle`, `walk`, `turnaround`, or empty; `3D-3`, [design 0106](0106-3d3-honest-autorig-options.md)).
- `preferred_provider: Option<String>` — `None` / `"builtin"` (built-in only), `"auto"` (try
  Blender, fall back to built-in on non-cancel/non-timeout failure), or `"blender"` (explicit
  Blender routing via `3D-2`, hard error on failure via `3D-3`; `submit --preferred-provider`).

On the worker, `TaskRunner::execute_auto_rig_workload` (`crates/worker/src/runner.rs`) routes
by `preferred_provider`:
1. **Built-in Pure-Rust Rigging Engine (`preferred_provider = None | "builtin"`, or `"auto"` fallback):**
   - `mesh_loader::load_mesh_from_bytes` parses binary `.glb` or ASCII `.obj` geometry.
   - `landmark::extract_landmarks` performs 3×3 symmetric eigendecomposition PCA orientation and
     50-slab vertical slicing (`biped`, `quadruped`, or `generic` presets; `0.25`
     `landmark_extraction`).
   - `armature::build_standard_armature` builds the preset topological DAG (`biped` 15 joints,
     `quadruped` 19 joints, or `generic` 5 axial joints) and computes column-major 4×4 Inverse Bind
     Matrices (`0.50` `armature_ibm`).
   - `skinning::compute_skin_weights` computes surface geodesic bone weights with a sagittal
     symmetry barrier and top-4 `JOINTS_0` / `WEIGHTS_0` unity normalization (`0.75`
     `geodesic_skinning`).
   - `anim_synth::ClipSynthesizer::synthesize_all` generates procedural quaternion/translation TRS
     keyframe tracks (`idle`, `walk`, `turnaround`), and `gltf_export::export_rigged_glb` packs the
     skinned mesh, `Skin`, `Node` hierarchy, and `Animation` channels into a binary `.glb` returned
     in `TaskResult::asset_bytes` with `device_name = Some("OxideSwarm-AutoRig-Builtin")` (`1.00`
     `animation_export`).
2. **Supervised Headless Blender Provider (`preferred_provider = "blender"` or `"auto"`):**
   - `autorig::blender_provider::resolve_blender_binary` delegates to
     `rusty_grid_core::capabilities::resolve_blender_binary` (`--blender-path`,
     `RUSTY_GRID_BLENDER_PATH`, `OXIDE_SWARM_BLENDER_PATH`, `BLENDER_PATH`, `PATH`, and standard
     macOS/Linux/Windows install paths).
   - `BlenderRigProvider::execute_rigging` (`crates/worker/src/autorig/blender_provider.rs`)
     detects `.glb`, `.gltf`, or `.obj` via magic bytes (`detect_mesh_format`), writes the matching
     input extension, and materializes `engines/autorig/blender_rig.py` (reading the on-disk script
     if found via `resolve_blender_rig_script`, or falling back to `EMBEDDED_BLENDER_RIG_SCRIPT`
     compiled in via `include_str!`) into a temporary directory, then invokes
     `blender --background --factory-startup --python-exit-code 1 --python blender_rig.py -- --input ... --output ...`
     under `execute_process_supervised` with the task's `timeout_secs`, `child_pid`, and cancel
     token (`3D-3`, [design 0106](0106-3d3-honest-autorig-options.md)).
   - Explicit `"blender"` fails honestly on missing/failing/invalid Blender rather than falling back
     silently; `"auto"` falls back to built-in Rust on non-cancel/non-timeout failure and reports
     the actual provider (`"OxideSwarm-AutoRig-Blender"` vs `"OxideSwarm-AutoRig-Builtin"`).

### D3 Current subsystem limits (`3D-1`, `3D-2`, `3D-3`)

| Backlog ID | Status | Component | Current status (`docs/BACKLOG.md`) |
|---|---|---|---|
| `3D-1` | Implemented (D3 stub) / Planned (neural model) | `engines/generative_3d/entrypoint.py`, `crates/worker/src/gen3d/sdf.rs` | `engines/generative_3d/entrypoint.py` is a stub with no model code that calls `sys.exit(1)` unconditionally (decision D3 / design `0017` kept the pure-Rust SDF tier and fails `--engine triposr` honestly). Tier 0 procedural SDF selects among four fixed analytical presets (`HumanoidDummy`, `RobotTorso`, `StylizedCharacter`, `TestOrb`) by prompt keyword rather than open-vocabulary text-to-3D, and rejects `--image` inputs. |
| `3D-2` | Implemented (PR `#414`, [design 0105](0105-3d2-vram-blender-routing.md)) | `crates/master/src/{scheduler.rs,queue.rs,worker_index.rs,reaper.rs}`, `crates/cli/` | Wired `TaskView::requires_blender` / `WorkerCapabilities::has_blender` capability routing and `SchedulerConfig::required_vram_mb` preset VRAM thresholds (`2048` / `4096` / `6144` MB) across scheduling, straggler checks, and CLI preflight while preserving CPU-only execution for `Auto`, `Sdf`, and non-GPU `"fast"`/`"standard"` defaults (`BUG-3`). |
| `3D-3` | Implemented (PR `#414`, [design 0106](0106-3d3-honest-autorig-options.md)) | `crates/core/src/task.rs`, `crates/worker/src/{autorig/,gen3d/,runner.rs}`, `engines/autorig/blender_rig.py` | Validated `rig_preset` (`biped` 15-joint, `quadruped` 19-joint, `generic` 5-joint), `embed_animations` (`idle`, `walk`, `turnaround`), and `preferred_provider` (`None`/`builtin`/`auto`/`blender`) upfront; added magic-byte `.glb`/`.gltf`/`.obj` detection, honest provider errors and `device_name` labels, and cooperative timeout/cancellation (`<= 1 s`) across Blender and blocking Rust 3D/AutoRig workloads. |

### D4 Worker service installer deployment of `engines/` and `OXIDESWARM_GEN3D_SCRIPT`

To ensure background worker daemons started outside a repository working directory can locate
`engines/generative_3d/entrypoint.py` and `engines/autorig/blender_rig.py` when `engines/` was
deployed alongside the installer:
- **`packaging/macos/install_mac_daemon.sh`:** copies `${WORKSPACE_ROOT}/engines` (when present) to
  `${WORK_DIR}/engines` owned by `${RUN_USER}:${RUN_GROUP}`, and sets `OXIDESWARM_GEN3D_SCRIPT` to
  `${WORK_DIR}/engines/generative_3d/entrypoint.py` in the LaunchDaemon `.plist`
  `EnvironmentVariables` dictionary only when `entrypoint.py` exists after the copy.
- **`packaging/windows/install_windows_service.ps1`:** copies `..\..\engines` (when present) to
  `$InstallDir\engines` and includes `<env name="OXIDESWARM_GEN3D_SCRIPT" value="$gen3dScriptPath" />`
  in the generated WinSW service XML only when `$gen3dScriptPath` exists after the copy (without
  setting `OXIDESWARM_GEN3D_SCRIPT` machine-wide).
- **`packaging/android/termux/install_termux_daemon.sh` & `start_worker.sh`:** copies `engines/`
  (when present next to the installer or repo root) to `${HOME}/.local/share/oxideswarm/engines`
  and exports `OXIDESWARM_GEN3D_SCRIPT="${HOME}/.local/share/oxideswarm/engines/generative_3d/entrypoint.py"`
  in `start_worker.sh` and the generated Termux:Boot hook when the script is present.

## Compatibility

No wire protocol or CLI flag changes. Existing `TaskSpec::Generative3D` and `TaskSpec::AutoRig`
payloads remain binary- and JSON-compatible.

## Security

- External 3D (`entrypoint.py`) and Blender (`blender_rig.py`) subprocesses run through
  `TaskRunner::execute_process_supervised`, which strips cluster/mesh secrets
  (`OXIDESWARM_SECRET`, `OXIDESWARM_SECRET_FILE`, `OXIDE_MESH_TOKEN`) and isolates child processes
  in process groups / Windows Job Objects; both `entrypoint.py` and `blender_rig.py` propagate the
  task's `timeout_secs`, `child_pid`, and cancel token, and the blocking in-process SDF and
  built-in rigging paths poll a cooperative stop flag so timeouts and cancellations settle within
  `<= 1 s` (`3D-3`, [design 0106](0106-3d3-honest-autorig-options.md)).
- Installed `engines/` directories are owned by root/Administrators or the service account and do
  not contain secrets.

## Test plan

- `cargo fmt --all -- --check`
- `python tests/test_launcher_scripts.py` (verifies line endings, installer safety, and dry-run
  behaviour with and without `engines/`).
- `python tests/test_m1_challenger_hygiene.py`

## Work items

| ID | Item | Files | Done when | Status |
|---|---|---|---|---|
| W1 | Write design record `0023` for the 3D and auto-rigging subsystem | `docs/design/0023-generative-3d-and-autorig-subsystem.md`, `docs/README.md` | Architecture, specs, env vars, and `3D-1`/`3D-2`/`3D-3` limits documented | Implemented |
| W2 | Document the 3D subsystem in `README.md` and `CLAUDE.md` | `README.md`, `CLAUDE.md` | `README.md` has a 3D subsystem section and `CLAUDE.md` `worker` entry lists `gen3d` and `autorig` | Implemented |
| W3 | Deploy `engines/` and set `OXIDESWARM_GEN3D_SCRIPT` in worker installers | `packaging/macos/install_mac_daemon.sh`, `packaging/windows/install_windows_service.ps1`, `packaging/android/termux/install_termux_daemon.sh`, `packaging/android/termux/start_worker.sh` | Installers copy `engines/` when available and set `OXIDESWARM_GEN3D_SCRIPT` only when `entrypoint.py` exists | Implemented |
| W4 | Mark `DOC-5` fixed in `docs/BACKLOG.md` | `docs/BACKLOG.md` | `DOC-5` marked fixed with changelog entry | Implemented |

## Status log

- 2026-11-04: Design record created and `DOC-5` implemented on branch `win/doc-5-3d-subsystem`.
- 2026-11-04: Corrected `3D-2` vs `3D-3` mapping against `docs/BACKLOG.md`, documented `entrypoint.py` as a stub (`3D-1`) and AutoRig preset/OBJ/timeout/fallback gaps as `Planned` under `3D-3`, and gated installer `OXIDESWARM_GEN3D_SCRIPT` on `entrypoint.py` existence without setting a machine-wide Windows variable.
- 2026-12-05: Synced Status header, D2, D3, and Security sections with merged PR `#414` (`78d0d0f6`: `fdb5c924` / `0e174be2` `3D-2` [design 0105](0105-3d2-vram-blender-routing.md) and `d1915730` `3D-3` [design 0106](0106-3d3-honest-autorig-options.md)). All four `DOC-5` items (`W1`–`W4`), `3D-2`, and `3D-3` are `Implemented`; only a neural model in `engines/generative_3d/entrypoint.py` (`3D-1`) remains `Planned`.
