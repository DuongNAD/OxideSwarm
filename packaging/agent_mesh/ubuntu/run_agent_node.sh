#!/usr/bin/env bash
# ==============================================================================
# run_agent_node.sh — OxideSwarm Agent Node Runner for Ubuntu / Debian Linux
#
# Supports: Ubuntu 20.04, 22.04, 24.04 LTS (x86_64 & aarch64)
# Features: Outbound WebSocket mesh connection, auto-restart, systemd integration
# ==============================================================================

set -euo pipefail

RAW_HOST="$(hostname -s 2>/dev/null || hostname 2>/dev/null || printf 'unknown')"
RAW_HOST="${RAW_HOST%%.*}"
DEFAULT_NODE_ID="node-ubuntu-$(printf '%s' "$RAW_HOST" | tr '[:upper:]' '[:lower:]' | tr -cd 'a-z0-9._-')"
if [[ -z "$DEFAULT_NODE_ID" || "$DEFAULT_NODE_ID" == "node-ubuntu-" ]]; then
    DEFAULT_NODE_ID="node-ubuntu-unknown"
fi

HUB_URL=""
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
HUB_URL="${HUB_URL:-ws://127.0.0.1:8088/ws}"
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

echo "========================================================"
echo "   OxideSwarm Ubuntu / Linux Agent Node Runner          "
echo "========================================================"
echo "Hub URL:  $HUB_URL"
echo "Node ID:  $NODE_ID"
echo "Platform: Ubuntu / Linux ($(uname -m))"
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

# Find binary (refuse symlinks on local binary or fallback script)
BINARY=""
for cand in "./target/release/agent-mesh" "./target/debug/agent-mesh"; do
    if [ -L "$cand" ]; then
        echo "[ERROR] Refusing symlinked agent binary: $cand" >&2
        exit 1
    fi
    if [[ -f "$cand" ]]; then
        BINARY="$cand"
        break
    fi
done
if [ -L "scripts/agent_node.py" ]; then
    echo "[ERROR] Refusing symlinked fallback script: scripts/agent_node.py" >&2
    exit 1
fi

while true; do
    if [[ -n "$BINARY" && -x "$BINARY" ]]; then
        echo "[INFO] Starting native agent: $BINARY node --hub $HUB_URL --id $NODE_ID --platform ubuntu ${NO_SHELL_FLAG:+$NO_SHELL_FLAG}"
        "$BINARY" node --hub "$HUB_URL" --id "$NODE_ID" --platform ubuntu ${NO_SHELL_FLAG:+"$NO_SHELL_FLAG"} || true
    else
        echo "[INFO] Native binary not found. Launching Python agent node fallback..."
        PYTHON_BIN="python3"
        if ! command -v python3 >/dev/null 2>&1; then
            PYTHON_BIN="python"
        fi
        "$PYTHON_BIN" scripts/agent_node.py --hub "$HUB_URL" --id "$NODE_ID" --platform ubuntu ${NO_SHELL_FLAG:+"$NO_SHELL_FLAG"} || true
    fi

    echo "[WARN] Agent stopped or disconnected. Reconnecting in 3 seconds..."
    sleep 3
done
