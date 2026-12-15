#!/usr/bin/env bash
# ==============================================================================
# run_agent_node_adb.sh — Host script to cross-compile, push and run on Android via ADB
#
# Prerequisite: Android device connected via ADB with USB debugging enabled.
# Architecture: aarch64-linux-android (ARM64)
# ==============================================================================

set -euo pipefail

HUB_URL=""
DEFAULT_NODE_ID="node-android-adb"
NODE_ID=""
NO_SHELL_FLAG=""
if [[ "${OXIDE_MESH_NO_SHELL:-0}" == "1" ]]; then
    NO_SHELL_FLAG="--no-shell"
fi
for arg in "$@"; do
    case "$arg" in
        --no-shell)
            NO_SHELL_FLAG="--no-shell"
            ;;
        -*)
            echo "[ERROR] Unknown option: $arg" >&2
            exit 1
            ;;
        *)
            if [[ -z "$HUB_URL" ]]; then
                HUB_URL="$arg"
            elif [[ -z "$NODE_ID" ]]; then
                NODE_ID="$arg"
            else
                echo "[ERROR] Unexpected extra argument: $arg" >&2
                exit 1
            fi
            ;;
    esac
done
if [[ -z "$HUB_URL" ]]; then
    echo "Usage: run_agent_node_adb.sh <ws://HUB_HOST:PORT/ws> [NODE_ID] [--no-shell]  (token: export OXIDE_MESH_TOKEN=...)" >&2
    exit 1
fi
NODE_ID="${NODE_ID:-$DEFAULT_NODE_ID}"

case "$HUB_URL" in
    ws://*|wss://*) ;;
    *)
        echo "[ERROR] Invalid Hub URL (must start with ws:// or wss://): $HUB_URL" >&2
        exit 1
        ;;
esac
if ! printf '%s\n' "$HUB_URL" | LC_ALL=C grep -Eq '^[][A-Za-z0-9._:/?=%@#&+-]+$'; then
    echo "[ERROR] Refusing Hub URL containing unsafe shell characters: $HUB_URL" >&2
    exit 1
fi
if ! printf '%s\n' "$NODE_ID" | LC_ALL=C grep -Eq '^[A-Za-z0-9][A-Za-z0-9._-]*$'; then
    echo "[ERROR] Refusing unsafe Node ID (expected [A-Za-z0-9][A-Za-z0-9._-]*): $NODE_ID" >&2
    exit 1
fi
if [[ -n "${OXIDE_MESH_TOKEN:-}" ]]; then
    case "$OXIDE_MESH_TOKEN" in
        *$'\n'*|*$'\r'*)
            echo "[ERROR] Refusing OXIDE_MESH_TOKEN containing newline or carriage return." >&2
            exit 1
            ;;
    esac
fi

echo "========================================================"
echo "   OxideSwarm Android Standalone Binary Deployer (ADB)  "
echo "========================================================"
echo "Target Hub: $HUB_URL"
echo "Node ID:    $NODE_ID"
if [[ -n "$NO_SHELL_FLAG" ]]; then
    echo "Shell:      disabled (--no-shell active)"
fi
echo ""

# 1. Check ADB connection
echo "[INFO] Checking ADB devices..."
adb devices
DEVICE_COUNT=$(adb devices | grep -v "List" | grep "device$" | wc -l || true)
if [[ "$DEVICE_COUNT" -eq 0 ]]; then
    echo "[ERROR] No authorized Android device detected via ADB."
    exit 1
fi

# 2. Check or build binary
TARGET_BIN="target/aarch64-linux-android/release/agent-mesh"
if [[ ! -f "$TARGET_BIN" ]]; then
    if [[ -f "target/aarch64-linux-android/release/rusty-grid" ]]; then
        TARGET_BIN="target/aarch64-linux-android/release/rusty-grid"
    else
        echo "[INFO] Compiling agent-mesh for aarch64-linux-android..."
        cargo build --release --target aarch64-linux-android -p agent_mesh || true
        if [[ ! -f "$TARGET_BIN" && -f "build_android_worker.sh" ]]; then
            bash build_android_worker.sh --release || true
            TARGET_BIN="target/aarch64-linux-android/release/rusty-grid"
        fi
    fi
fi
if [ -L "$TARGET_BIN" ]; then
    echo "[ERROR] Refusing symlinked Android binary: $TARGET_BIN" >&2
    exit 1
fi
if [[ ! -f "$TARGET_BIN" ]]; then
    echo "[ERROR] Built Android binary not found: $TARGET_BIN" >&2
    exit 1
fi

# 3. Push to Android /data/local/tmp/
REMOTE_PATH="/data/local/tmp/agent-mesh"
echo "[INFO] Pushing binary to Android: $REMOTE_PATH..."
adb push "$TARGET_BIN" "$REMOTE_PATH"
adb shell "chmod +x $REMOTE_PATH"

# 4. Launch on Android device
echo "[INFO] Starting OxideSwarm Agent on Android device..."
# The hub token (if any) goes through standard input, never through the command line: the remote
# shell reads it into OXIDE_MESH_TOKEN and exports it to the agent, so `adb shell`'s arguments (and
# the process list of this host and of the phone) hold no token. Nothing is written to the phone.
REMOTE_CMD="$REMOTE_PATH node --hub '$HUB_URL' --id '$NODE_ID' --platform android${NO_SHELL_FLAG:+ $NO_SHELL_FLAG}"
if [[ -n "${OXIDE_MESH_TOKEN:-}" ]]; then
    printf '%s\n' "$OXIDE_MESH_TOKEN" | adb shell "IFS= read -r OXIDE_MESH_TOKEN; export OXIDE_MESH_TOKEN; exec $REMOTE_CMD"
else
    adb shell "$REMOTE_CMD"
fi
