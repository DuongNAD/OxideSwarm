#!/data/data/com.termux/files/usr/bin/bash
# ==============================================================================
# run_agent_node_termux.sh — OxideSwarm Agent Node Runner for Android (Termux)
#
# Supports: Android 7.0+ (ARM64-v8a / aarch64) without root
# Features: Termux wake-lock integration, outbound WebSocket, auto-reconnect
# ==============================================================================

set -euo pipefail

HUB_URL=""
DEFAULT_NODE_ID="node-android-termux"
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
    echo "Usage: run_agent_node_termux.sh <ws://HUB_HOST:PORT/ws> [NODE_ID] [--no-shell]  (token: export OXIDE_MESH_TOKEN=...)" >&2
    exit 1
fi
NODE_ID="${NODE_ID:-$DEFAULT_NODE_ID}"

case "$HUB_URL" in
    ws://*|wss://*)
        case "$HUB_URL" in
            *[[:space:]]*)
                echo "[ERROR] Invalid Hub URL (contains whitespace): $HUB_URL" >&2
                exit 1
                ;;
        esac
        ;;
    *)
        echo "[ERROR] Invalid Hub URL (must start with ws:// or wss://): $HUB_URL" >&2
        exit 1
        ;;
esac
case "$NODE_ID" in
    ''|-*|*[[:space:]]*)
        echo "[ERROR] Invalid Node ID: $NODE_ID" >&2
        exit 1
        ;;
esac
if [ -L "scripts/agent_node.py" ]; then
    echo "[ERROR] Refusing symlinked agent script: scripts/agent_node.py" >&2
    exit 1
fi

echo "========================================================"
echo "   OxideSwarm Android (Termux) Agent Node Runner        "
echo "========================================================"
echo "Hub URL:  $HUB_URL"
echo "Node ID:  $NODE_ID"
echo "Platform: Android (Termux userspace, $(uname -m))"
if [[ -n "$NO_SHELL_FLAG" ]]; then
    echo "Shell:    disabled (--no-shell active)"
fi
echo ""

# A hub that is reachable beyond this machine requires its token (OXIDE_MESH_TOKEN, or --token).
case "$HUB_URL" in
    ws://127.0.0.1:*|ws://127.0.0.1/*|ws://localhost:*|ws://localhost/*|'ws://[::1]:'*|'ws://[::1]/'*) ;;
    *)
        if [[ -z "${OXIDE_MESH_TOKEN:-}" ]]; then
            echo "[WARN] OXIDE_MESH_TOKEN is not set; a hub bound beyond localhost will reject this node (export OXIDE_MESH_TOKEN=<hub token>)."
        fi
        if [[ "$HUB_URL" == ws://* ]]; then
            echo "[WARN] ws:// is not encrypted: the token and every command cross the network in clear text."
            echo "       Use wss:// behind a TLS proxy, or a VPN / SSH tunnel; never expose the hub to the Internet."
        fi
        ;;
esac

# 1. Acquire Termux wake lock to prevent Doze Mode CPU freeze (and release on stop)
cleanup_wakelock() {
    if command -v termux-wake-unlock >/dev/null 2>&1; then
        termux-wake-unlock 2>/dev/null || true
    fi
}
trap cleanup_wakelock EXIT INT TERM
if command -v termux-wake-lock >/dev/null 2>&1; then
    echo "[INFO] Acquiring Termux Wake Lock..."
    termux-wake-lock
fi

# 2. Check for python & websockets
if ! command -v python >/dev/null 2>&1; then
    echo "[INFO] Installing python in Termux..."
    pkg update -y && pkg install -y python python-pip
fi

if ! python -c "import websockets" >/dev/null 2>&1; then
    echo "[INFO] Installing websockets python package..."
    pip install websockets
fi

# 3. Execution loop
while true; do
    echo "[INFO] Launching OxideSwarm Agent Node..."
    python scripts/agent_node.py --hub "$HUB_URL" --id "$NODE_ID" --platform android ${NO_SHELL_FLAG:+"$NO_SHELL_FLAG"} || true
    echo "[WARN] Agent stopped or disconnected. Reconnecting in 3 seconds..."
    sleep 3
done
