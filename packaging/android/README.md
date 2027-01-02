# OxideSwarm Android Worker Deployment & Architecture Guide

Welcome to the complete deployment and background execution guide for **OxideSwarm** on Android. This package enables standard Android smartphones and tablets (ARM64-v8a, API 24+ / Android 7.0 through Android 15+) to participate as active computational worker nodes in an OxideSwarm distributed grid.

---

## 1. The Challenge of Android Background Execution

Android's power-management architecture is designed to restrict and suspend background applications to preserve battery life and memory:

```
┌────────────────────────────────────────────────────────────────────────┐
│                   Android OS Power Management Obstacles                │
├────────────────────────────────────────────────────────────────────────┤
│ 1. Screen Off ──► Shallow Doze (Network paused, syncs deferred)        │
│ 2. Stationary ──► Deep Doze (Network blocked, CPU wake locks ignored)  │
│ 3. Background ──► Linux Cgroup Freezer (CachedAppOptimizer SIGSTOP)    │
│ 4. Heavy CPU  ──► Android 12+ Phantom Process Killer (SIGKILL signal 9)│
│ 5. Low RAM    ──► LMKD terminates cached processes (oom_score_adj 900)│
│ 6. OEM Power  ──► Custom vendor task killers (Samsung, Xiaomi, etc.)   │
└────────────────────────────────────────────────────────────────────────┘
```

Without specialized packaging, a background worker process will be frozen or terminated within **3 to 15 minutes** of turning off the phone screen.

OxideSwarm offers two deployment paths:
* **Path A:** Native Android Foreground Service App (`packaging/android/app/`). Embeds the native library (`liboxideworker.so`) and supports cluster secret authentication via `nativeSetClusterSecret`.
* **Path B:** Termux Background Daemon (`packaging/android/termux/`). Works with the cluster secret today and provides a full Linux userspace for volunteer computing.

> **What the phone needs to join a grid.** The master's *cluster* address, `HOST:8088` (8080 is the dashboard and
> never works), and a copy of the master's `cluster.secret` (a master reachable beyond loopback creates
> `~/.oxideswarm/cluster.secret` on its first start; copy it with `scp` or a USB stick, never chat or e-mail).
> Without the secret the worker refuses to follow a remote master. Model and caveats: [../../docs/SECURITY.md](../../docs/SECURITY.md).

---

## 2. Path A: Native Android Foreground Service App

Located in `packaging/android/app/`, this is a Kotlin Android application targeting modern Android (`compileSdk 34`, `minSdk 24`). The Gradle project builds a debug APK with `arm64-v8a` and `x86_64` JNI libraries, runs `lintDebug`, and runs JVM unit tests in the CI `android app` job (`AND-1`). Unified settings, live status, sleep evacuation, and emulator/phone verification remain open (`AND-2` to `AND-5` in [../../docs/BACKLOG.md](../../docs/BACKLOG.md)); use the Termux Background Daemon (Path B below) for a tested Android worker today.

### 2.1 Architectural Blueprint

```
┌──────────────────────────────────────────────────────────────────────────┐
│                   Android Process (com.oxideswarm.worker)                │
│                   oom_score_adj <= 200 (PERCEPTIBLE_APP)                 │
├──────────────────────────────────────────────────────────────────────────┤
│  ┌────────────────────────────────────────────────────────────────────┐  │
│  │ MainActivity (Kotlin / Material Design 3)                          │  │
│  │ - Coordinator Address, Worker Name, Cores & RAM Limit              │  │
│  │ - One-Tap Battery Exemption Intent & OEM Deep Links                │  │
│  │ - Live Monospace Terminal Log Streaming                            │  │
│  └────────────────────────────────────────────────────────────────────┘  │
│                                    ▲                                     │
│                                    │ Service Binding                     │
│                                    ▼                                     │
│  ┌────────────────────────────────────────────────────────────────────┐  │
│  │ OxideWorkerService (Persistent Foreground Service)                 │  │
│  │ - Ongoing Status Bar Notification (Live task telemetry)            │  │
│  │ - PowerManager.PARTIAL_WAKE_LOCK ("OxideSwarm::CpuWakeLock")       │  │
│  │ - WifiManager.WIFI_MODE_FULL_LOW_LATENCY (API 29+, fallback HIGH_PERF)│  │
│  │ - Android 14+ foregroundServiceType="specialUse|dataSync"          │  │
│  │ - START_STICKY auto-resurrection on memory normalization           │  │
│  └────────────────────────────────────────────────────────────────────┘  │
│                                    ▲                                     │
│                                    │ Execution Dispatch                  │
│                                    ▼                                     │
│  ┌─────────────────────────────────┴──────────────────────────────────┐  │
│  │ Dual-Engine Runner Layer                                           │  │
│  │                                                                    │  │
│  │  [Primary] OxideWorkerBridge (In-Process JNI)                      │  │
│  │  - Loads 'liboxideworker.so' via dlopen                            │  │
│  │  - Executes Tokio Multi-Thread Runtime on native POSIX pthread     │  │
│  │  - The worker loop is not a child process (see 2.2 for tasks)      │  │
│  │  - Full SELinux W^X (Write XOR Execute) compliance                 │  │
│  │                                                                    │  │
│  │  [Fallback] ManagedProcessRunner (Binary Process Supervision)      │  │
│  │  - Executes standalone 'rusty-grid' ELF binary                     │  │
│  │  - Concurrent stdout/stderr stream piping & crash auto-restart     │  │
│  └────────────────────────────────────────────────────────────────────┘  │
│                                    ▲                                     │
│                                    │ ACTION_BOOT_COMPLETED               │
│  ┌─────────────────────────────────┴──────────────────────────────────┐  │
│  │ BootCompletedReceiver (Auto-start on System Boot)                  │  │
│  └────────────────────────────────────────────────────────────────────┘  │
└──────────────────────────────────────────────────────────────────────────┘
```

### 2.2 Why In-Process JNI
1. **The worker is not a phantom child process:** When an Android app spawns a child process using `ProcessBuilder` or `fork()`, Android 12+ monitors its CPU usage. If it consumes heavy CPU in the background, `ActivityManagerService` terminates it with `SIGKILL` (Phantom Process Killer). With In-Process JNI the Rust runtime and the worker loop live on native threads within the app process, so the worker itself is not subject to PPK. **Caveat:** the task runner still launches a child process for every `command`, `shell` and `compile` task (`tokio::process::Command`), and those children *are* exposed to PPK; only the built-in in-process task types are not. Raise the limit as described in 3.4 if you run command tasks on the phone.
2. **SELinux W^X Compliance:** Android 10+ strictly prohibits executing binaries from writable app directories (`/data/data/...`). JNI libraries (`liboxideworker.so`) reside in the OS-managed read-only `nativeLibraryDir`, adhering to SELinux security rules.
3. **Elevated Priority Inheritance:** The Rust Tokio runtime inherits the Foreground Service's `oom_score_adj <= 200`.

### 2.3 Compiling & Installing the APK

#### Step 1 - build the native worker library (mandatory):
The Gradle project does not compile Rust. Without `liboxideworker.so` in `app/app/src/main/jniLibs/arm64-v8a/` the app reports "Native JNI library not loaded" or "Worker binary not found" and never joins the grid.
```bash
# From the repository root (needs the Android NDK and the Rust targets; --check verifies them)
packaging/android/build_android_jni.sh --check
packaging/android/build_android_jni.sh --release --locked --target aarch64-linux-android
packaging/android/build_android_jni.sh --release --locked --target x86_64-linux-android
# -> packaging/android/app/app/src/main/jniLibs/{arm64-v8a,x86_64}/liboxideworker.so
```

#### Step 2 - build the APK from CLI:
```bash
cd packaging/android/app

# Debug APK (signed with the debug key, installable directly)
./gradlew assembleDebug
# -> app/build/outputs/apk/debug/app-debug.apk
# `assembleRelease` produces app-release-unsigned.apk, which Android refuses to install until you sign it.
```

#### Installing via ADB:
```bash
adb install -r app/build/outputs/apk/debug/app-debug.apk
# Launch MainActivity
adb shell am start -n com.oxideswarm.worker/.MainActivity
```

### 2.4 First-Time Configuration Walkthrough
1. **Grant Notification Permission:** On Android 13+, tap "Allow" when prompted for notification permissions (required for foreground service visibility).
2. **Exempt from Battery Optimizations:** Tap the **"Disable Battery Optimization"** button. Android will display a system dialog asking to let the app always run in the background. Tap **"Allow"**.
3. **Configure Coordinator Address:** Enter the master's *cluster* address, IP and port **8088** (e.g. `<MASTER_IP>:8088`), or a P2P ticket. Not 8080: that is the dashboard.
4. **Tap "Start Worker":** The worker connects, displays an ongoing status notification, and begins sending RRC-aware adaptive heartbeats (`10 s` while a task is active on cellular, `25 s` when idle on cellular, `60 s` on Wi-Fi/Ethernet, with `3 s` as the non-adaptive fallback default).

> **Cluster secret:** paste the master's secret (hex) into the secret field before tapping Start; a master with a
> non-loopback `--listen` requires it. The app keeps it in its own preferences file (`worker_secure_tokens.xml`), which
> is excluded from cloud backups and device transfers, and the worker service reads it from there. The in-process
> worker gets it through `nativeSetClusterSecret`; the external-process engine gets it in the `OXIDESWARM_SECRET`
> environment variable, never on its command line. A secret the native library rejects stops the start and the app
> shows the reason; an empty field clears the secret.
>
> The in-process worker keeps its task sandboxes in `<app cache dir>/sandboxes` (the service hands that path to the
> native library before starting it). If the directory cannot be created the worker does not start and the app shows
> the reason (`ERROR: The sandbox base directory ... is not writable`).

---

## 3. Path B: Termux Background Daemon

For automated test environments, headless mobile clusters, or power users, OxideSwarm provides a complete suite of scripts to run `rusty-grid` directly inside Termux.

### 3.1 Termux Files & Components
* `install_termux_daemon.sh`: One-click setup script inside Termux that installs packages, sets binary permissions, installs `termux-api` wake-lock hooks, configures Termux:Boot, and guides battery optimization.
* `start_worker.sh`: Supervisor script that holds `termux-wake-lock`, manages background daemon redirection, monitors process health, and auto-restarts on network drops.
* `start-oxideswarm`: Termux:Boot script located at `~/.termux/boot/start-oxideswarm` to automatically boot the worker on device startup.

### 3.2 Prerequisites for Termux
1. **Install Termux from F-Droid:** (Do NOT use the outdated Google Play release).
   * Termux: [https://f-droid.org/packages/com.termux/](https://f-droid.org/packages/com.termux/)
   * Termux:Boot: [https://f-droid.org/packages/com.termux.boot/](https://f-droid.org/packages/com.termux.boot/)
   * Termux:API: [https://f-droid.org/packages/com.termux.api/](https://f-droid.org/packages/com.termux.api/)

### 3.3 Installation Instructions

1. **Push the cross-compiled binary to your phone:**
   ```bash
   adb push target/aarch64-linux-android/release/rusty-grid /sdcard/Download/
   adb push packaging/android/termux/*.sh /sdcard/Download/
   adb push packaging/android/termux/start-oxideswarm /sdcard/Download/
   ```

2. **Open Termux and run the installer:**
   ```bash
   # Grant storage permission if needed
   termux-setup-storage

   # Move installer scripts to home
   cp /sdcard/Download/install_termux_daemon.sh ~/
   chmod +x ~/install_termux_daemon.sh
   bash ~/install_termux_daemon.sh
   ```

3. **Tell the worker where the master is and give it the secret** (the installer writes a config with these lines
   commented out; `start_worker.sh` refuses to start without a master):
   ```bash
   nano ~/.config/oxideswarm/rusty-grid.toml        # master = "<MASTER_IP>:8088"   (or p2p_ticket = '...')
   pkg install -y openssh && mkdir -p ~/.oxideswarm
   scp user@master:~/.oxideswarm/cluster.secret ~/.oxideswarm/cluster.secret && chmod 600 ~/.oxideswarm/cluster.secret
   ```

4. **Managing the Termux Worker:**
   ```bash
   # Start worker in background (the config file decides the master; --master HOST:8088 overrides it for one run)
   start_worker.sh --daemon

   # Check worker status, PID, and battery/temperature
   start_worker.sh --status

   # Tail live daemon logs
   start_worker.sh --logs

   # Stop the supervisor AND its worker process, and release the wake-lock
   start_worker.sh --stop
   ```
   The worker advertises no GPU (a phone has none the grid can use). `--simulate-gpu` exists for tests only: a simulated GPU makes the phone eligible for GPU tasks, which then run on the CPU.

### 3.4 Crucial Notice: Android 12+ Phantom Process Killer
If running `rusty-grid` under Termux on Android 12, 13, 14, or 15, Android's `ActivityManagerService` limits background child processes and may send `SIGKILL` after sustained CPU utilization.

To permanently disable this limit, connect the phone to your PC via USB and execute:
```bash
adb shell "/system/bin/device_config put activity_manager max_phantom_processes 2147483647"
```

---

## 4. Mobile Hardware Telemetry

The OxideSwarm worker automatically detects and advertises mobile-specific hardware telemetry in its heartbeats:

| Telemetry Metric | Kernel / System Path Queried | Description |
| :--- | :--- | :--- |
| **Battery Percentage** | `/sys/class/power_supply/battery/capacity` | Current state of charge (0–100%) |
| **Charging Status** | `/sys/class/power_supply/battery/status` | `Charging`, `Discharging`, `Full` |
| **Thermal Throttling** | `/sys/class/thermal/thermal_zone*/temp` | `detect_thermal_throttling` (`crates/core/src/capabilities.rs:1087`) flags kernel zone throttling at `temp >= 75_000` ($\ge 75^\circ\text{C}$), while `MobileLiveStatus` evaluates battery/skin thermal tiers at `37°C`, `40°C`, and `42°C` |
| **Cooling State** | `/sys/class/thermal/cooling_device*/cur_state` | Hardware governor throttling level |
| **SoC Model** | `getprop ro.soc.model` / `/proc/cpuinfo` | Identifies Qualcomm Snapdragon, MediaTek Dimensity, Google Tensor, etc. |

On the phone, the JNI bridge computes multi-tier battery and thermal status locally (`MobileLiveStatus::compute_battery_tier` and `MobileLiveStatus::compute_thermal_tier` in `crates/android_bridge/src/lib.rs:415-416` and `crates/core/src/capabilities.rs`): thermal tiers scale concurrency at `> 37.0°C` (`Warm`, half concurrency), `> 40.0°C` (`Hot`, max 1 task, no GPU/compile or multi-core tasks), and `> 42.0°C` (`Critical`, 0 tasks), and discharging battery tiers scale concurrency at `< 50%` (`Low`, half concurrency, no GPU/compile), `< 30%` (`SubLow`, max 1 task, no GPU/compile or multi-core tasks), and `< 15%` (`Critical`, 0 tasks). Because `MobileCapabilities::live_status()` currently sets `battery_temperature` and `thermal_tier` to `None` and `WorkerRegistry::update_mobile_telemetry` (`crates/master/src/registry.rs:615`) uses `MobileCapabilities::with_live_status`, the Master scheduler currently sees all four battery tiers on Android workers (`effective_scheduler_battery_tier`) but only `ThermalTier::Normal` or `ThermalTier::Warm` (via `thermal_throttled`) until `MOB-2` lands.

---

## 5. Verification & Acceptance Testing

To prove that the worker process cannot be suspended or frozen by the operating system, refer to the complete **10-Point Step-by-Step Evaluation Rubric**:
📄 **[`packaging/android/EVALUATION_RUBRIC.md`](./EVALUATION_RUBRIC.md)**

### Quick Smoke Test via ADB:
```bash
# 1. Assert Foreground Service OOM Score Elevation (must be <= 200)
PID=$(adb shell pidof com.oxideswarm.worker)
adb shell cat /proc/$PID/oom_score_adj

# 2. Assert Active Partial Wake Lock
adb shell dumpsys power | grep -A 5 "OxideSwarm::CpuWakeLock"

# 3. Simulate Deep Doze with Screen Off
adb shell dumpsys battery unplug
adb shell input keyevent 26
adb shell dumpsys deviceidle force-idle
adb shell dumpsys deviceidle step deep

# 4. Confirm Master continues receiving adaptive heartbeats (10s / 25s / 60s)
```

---

## 6. Directory Layout Reference

```
packaging/android/
├── README.md                      # This comprehensive guide
├── EVALUATION_RUBRIC.md           # 10-point empirical verification rubric
├── build_android_jni.sh           # Cross-compiles liboxideworker.so via Android NDK
├── app/                           # Native Android Foreground Service App
│   ├── build.gradle.kts           # Root build configuration
│   ├── settings.gradle.kts        # Root settings configuration
│   ├── gradle.properties          # JVM & AndroidX properties
│   ├── gradlew                    # Gradle wrapper script (Unix)
│   ├── gradlew.bat                # Gradle wrapper script (Windows)
│   ├── app/
│   │   ├── build.gradle.kts       # App module build configuration (SDK 34 / 24)
│   │   ├── proguard-rules.pro     # JNI & Service preservation rules
│   │   └── src/main/
│   │       ├── AndroidManifest.xml # FGS, WakeLock, and Boot declarations
│   │       ├── java/com/oxideswarm/worker/
│   │       │   ├── MainActivity.kt               # Control & Monitoring UI
│   │       │   ├── service/
│   │       │   │   ├── OxideWorkerService.kt     # Foreground Service + Locks
│   │       │   │   └── WorkerNotificationManager.kt # Dynamic status notification
│   │       │   ├── receiver/
│   │       │   │   └── BootCompletedReceiver.kt  # Auto-start on boot
│   │       │   ├── runner/
│   │       │   │   ├── WorkerEngine.kt           # Common engine interface
│   │       │   │   ├── OxideWorkerBridge.kt      # In-process JNI bridge
│   │       │   │   └── ManagedProcessRunner.kt   # Binary process supervisor
│   │       │   └── util/
│   │       │       ├── BatteryOptimizationHelper.kt # Doze whitelist helper
│   │       │       └── SystemInfoHelper.kt       # Hardware & OOM inspection
│   │       └── res/                              # Layouts, colors, themes, drawables
└── termux/                        # Termux Daemon Environment
    ├── install_termux_daemon.sh   # One-click Termux setup script
    ├── start_worker.sh            # Supervision daemon script with auto-restart
    └── start-oxideswarm           # Termux:Boot auto-start hook
```

---
**Maintained by:** OxideSwarm Core Engineering Team  
**License:** Apache-2.0 / MIT
