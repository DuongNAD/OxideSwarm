#!/usr/bin/env bash
# Run `cargo test` on another OxideSwarm machine twice (cold sync + warm reuse)
# and print a 5-line timing and sync summary.
#
# Usage:
#   bash examples/demo-cargo-test/run.sh [OPTIONS] [-- EXTRA_CARGO_TEST_ARGS...]
#
# Options:
#   --master <ADDR|TICKET>   Master address or P2P ticket (default: saved config / OXIDESWARM_MASTER)
#   --workspace <NAME>       Remote workspace name (default: demo-<sanitized-dir>)
#   --compare                Also run the same `cargo test` locally as a baseline
#   --isolation <off|fs>     Require worker isolation level (`--require-isolation`)
#   --os <macos|windows|linux>
#                            Pin remote worker OS (`--os`)
#   --worker <NAME>          Pin a specific remote worker (`--worker`)
#   --bin <PATH>             Path to the `oxideswarm` binary (default: OXIDESWARM_BIN or PATH)
#   -h, --help               Show this help text and exit
set -euo pipefail

usage() {
  local code="${1:-0}"
  cat <<'USAGE'
OxideSwarm demo: offload `cargo test` to a second machine (cold + warm run)

Usage:
  bash examples/demo-cargo-test/run.sh [OPTIONS] [-- EXTRA_CARGO_TEST_ARGS...]

Options:
  --master <ADDR|TICKET>      Master address or P2P ticket (default: saved config / OXIDESWARM_MASTER)
  --workspace <NAME>          Remote workspace name (default: demo-<dirname>)
  --compare                   Also run `cargo test` locally for a wall-clock comparison
  --isolation <off|fs>        Require worker isolation level (--require-isolation)
  --os <macos|windows|linux>  Require worker OS (--os)
  --worker <NAME>             Pin a specific worker (--worker)
  --env <KEY=VAL>             Pass an environment variable to the remote task (repeatable)
  --bin <PATH>                Path to oxideswarm binary (default: $OXIDESWARM_BIN or PATH)
  -h, --help                  Show this help and exit

Examples:
  bash examples/demo-cargo-test/run.sh
  bash examples/demo-cargo-test/run.sh --compare -- -p rusty_grid_core --lib
  bash examples/demo-cargo-test/run.sh --os windows --isolation fs --compare
USAGE
  exit "${code}"
}

die() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 1
}

die_usage() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 2
}

require_value() {
  local flag="$1" argc="$2" val="${3:-}"
  if [ "$argc" -lt 2 ] || [ -z "$val" ]; then
    die_usage "${flag} requires a value"
  fi
}

now_ms() {
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import time; print(int(time.time() * 1000))'
  else
    printf '%s000\n' "$(date +%s)"
  fi
}

format_ms() {
  local ms="$1"
  if [ "$ms" -lt 0 ]; then
    ms=0
  fi
  awk -v m="$ms" 'BEGIN { printf "%.2fs", m / 1000.0 }'
}

sanitize_workspace_name() {
  local raw="$1"
  local cleaned
  cleaned="$(printf '%s' "$raw" | LC_ALL=C tr '[:upper:]' '[:lower:]' | LC_ALL=C tr -cs 'a-z0-9-' '-' | sed 's/^-*//;s/-*$//' | cut -c1-48)"
  if [ -z "$cleaned" ]; then
    cleaned="project"
  fi
  printf 'demo-%s\n' "$cleaned"
}

validate_workspace_name() {
  case "$1" in
    ''|*[!abcdefghijklmnopqrstuvwxyz0123456789._-]*|.*|-*|_*|*.)
      die_usage "invalid --workspace '$1' (must start with lowercase alphanumeric, use only a-z0-9._-, and not end with '.')"
      ;;
  esac
  if [ "${#1}" -gt 64 ]; then
    die_usage "invalid --workspace '$1' (maximum 64 characters)"
  fi
}

extract_worker() {
  local out_file="$1"
  local w
  w="$(awk '/^Worker:[[:space:]]*/ { sub(/^Worker:[[:space:]]*/, ""); print; exit }' "$out_file" 2>/dev/null || true)"
  if [ -n "$w" ]; then
    printf '%s\n' "$w"
  else
    printf 'unknown\n'
  fi
}

extract_exec_ms() {
  local out_file="$1"
  awk '/^Execution Time:[[:space:]]*[0-9]+ms/ {
    sub(/^Execution Time:[[:space:]]*/, "");
    sub(/ms.*$/, "");
    print;
    exit
  }' "$out_file" 2>/dev/null || true
}

extract_sync_summary() {
  local err_file="$1"
  local line
  line="$(grep -E "^Workspace '.*': .*sent [0-9]+ of [0-9]+ blobs \(" "$err_file" | head -n 1 || true)"
  if [ -z "$line" ]; then
    printf 'n/a\n'
    return 0
  fi
  local sent_part
  sent_part="$(printf '%s\n' "$line" | sed -n 's/^.*sent \([0-9][0-9]* of [0-9][0-9]* blobs ([^)]*)\).*$/\1/p')"
  if [ -n "$sent_part" ]; then
    printf '%s\n' "$sent_part"
  else
    printf 'n/a\n'
  fi
}

MASTER=""
WORKSPACE=""
COMPARE=0
ISOLATION=""
REQ_OS=""
WORKER=""
BIN_OVERRIDE="${OXIDESWARM_BIN:-}"
CARGO_ARGS=()
EXTRA_ENVS=()
HAS_CARGO_HOME_ENV=0

while [ $# -gt 0 ]; do
  case "$1" in
    --master)
      require_value "$1" "$#" "${2:-}"
      MASTER="$2"
      shift 2
      ;;
    --workspace)
      require_value "$1" "$#" "${2:-}"
      WORKSPACE="$2"
      shift 2
      ;;
    --compare)
      COMPARE=1
      shift
      ;;
    --isolation)
      require_value "$1" "$#" "${2:-}"
      case "$2" in
        off|fs) ISOLATION="$2" ;;
        *) die_usage "--isolation must be 'off' or 'fs' (got '$2')" ;;
      esac
      shift 2
      ;;
    --os)
      require_value "$1" "$#" "${2:-}"
      case "$2" in
        macos|windows|linux) REQ_OS="$2" ;;
        *) die_usage "--os must be 'macos', 'windows', or 'linux' (got '$2')" ;;
      esac
      shift 2
      ;;
    --worker)
      require_value "$1" "$#" "${2:-}"
      case "$2" in
        *[[:space:]]*) die_usage "--worker must not contain whitespace" ;;
      esac
      WORKER="$2"
      shift 2
      ;;
    --env)
      require_value "$1" "$#" "${2:-}"
      case "$2" in
        *=*)
          env_key="${2%%=*}"
          if [ -z "$env_key" ]; then
            die_usage "--env key must not be empty (got '$2')"
          fi
          case "$env_key" in
            *[!ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_]*) die_usage "--env key contains invalid characters: '$env_key'" ;;
          esac
          EXTRA_ENVS+=("$2")
          case "$(printf '%s' "$env_key" | tr '[:lower:]' '[:upper:]')" in
            CARGO_HOME) HAS_CARGO_HOME_ENV=1 ;;
          esac
          ;;
        *) die_usage "--env must be KEY=VALUE (got '$2')" ;;
      esac
      shift 2
      ;;
    --bin)
      require_value "$1" "$#" "${2:-}"
      BIN_OVERRIDE="$2"
      shift 2
      ;;
    -h|--help)
      usage 0
      ;;
    --)
      shift
      while [ $# -gt 0 ]; do
        CARGO_ARGS+=("$1")
        shift
      done
      break
      ;;
    -*)
      die_usage "unknown option: $1 (pass extra cargo test args after '--')"
      ;;
    *)
      die_usage "unexpected argument: $1 (pass extra cargo test args after '--')"
      ;;
  esac
done

if [ ! -f "Cargo.toml" ]; then
  die "Cargo.toml not found in $(pwd). Run this script from a Rust project root."
fi

if [ -n "$BIN_OVERRIDE" ]; then
  if [ -L "$BIN_OVERRIDE" ]; then
    die "refusing symlink oxideswarm binary: $BIN_OVERRIDE"
  fi
  if [ ! -f "$BIN_OVERRIDE" ] || [ ! -x "$BIN_OVERRIDE" ]; then
    die "oxideswarm binary is not executable: $BIN_OVERRIDE"
  fi
  OX_BIN="$BIN_OVERRIDE"
else
  OX_BIN="$(command -v oxideswarm 2>/dev/null || true)"
  if [ -z "$OX_BIN" ]; then
    die "oxideswarm not found on PATH. Install it first (see README.md) or pass --bin <PATH>."
  fi
fi

if [ -z "$WORKSPACE" ]; then
  WORKSPACE="$(sanitize_workspace_name "$(basename "$(pwd)")")"
fi
validate_workspace_name "$WORKSPACE"

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/oxideswarm-demo.XXXXXX")"
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

DOCTOR_ARGS=(doctor)
SUBMIT_BASE=(submit --workspace "$WORKSPACE" --require-tool cargo --wait)
if [ -n "$MASTER" ]; then
  DOCTOR_ARGS+=(--master "$MASTER")
  SUBMIT_BASE+=(--master "$MASTER")
fi
if [ "$ISOLATION" = "fs" ]; then
  SUBMIT_BASE+=(--require-isolation fs)
  # Windows workers under --isolation fs reject relative CARGO_HOME paths; auto-inject only for Unix targets.
  if [ "$HAS_CARGO_HOME_ENV" -eq 0 ] && { [ "$REQ_OS" = "macos" ] || [ "$REQ_OS" = "linux" ]; }; then
    SUBMIT_BASE+=(--env CARGO_HOME=.cargo-home)
  fi
fi
if [ "${#EXTRA_ENVS[@]}" -gt 0 ]; then
  for env_pair in "${EXTRA_ENVS[@]}"; do
    SUBMIT_BASE+=(--env "$env_pair")
  done
fi
if [ -n "$REQ_OS" ]; then
  SUBMIT_BASE+=(--os "$REQ_OS")
fi
if [ -n "$WORKER" ]; then
  SUBMIT_BASE+=(--worker "$WORKER")
fi

if [ "${#CARGO_ARGS[@]}" -gt 0 ] && [ "${CARGO_ARGS[0]}" = "cargo" ]; then
  REMOTE_CMD=("${CARGO_ARGS[@]}")
else
  REMOTE_CMD=(cargo test)
  if [ "${#CARGO_ARGS[@]}" -gt 0 ]; then
    REMOTE_CMD+=("${CARGO_ARGS[@]}")
  fi
fi
SUBMIT_CMD=("${SUBMIT_BASE[@]}" -- "${REMOTE_CMD[@]}")

printf '==> [1/3] Checking cluster health (oxideswarm doctor)...\n'
"$OX_BIN" "${DOCTOR_ARGS[@]}"

run_submit_capture() {
  local out_file="$1" err_file="$2" rc=0
  set +e
  "$OX_BIN" "${SUBMIT_CMD[@]}" >"$out_file" 2>"$err_file"
  rc=$?
  set -e
  if [ -s "$err_file" ]; then
    cat "$err_file" >&2
  fi
  if [ -s "$out_file" ]; then
    cat "$out_file"
  fi
  return "$rc"
}

printf '\n==> [2/3] First remote run (cold sync + build) in workspace "%s"...\n' "$WORKSPACE"
COLD_OUT="$TMP_DIR/cold.out"
COLD_ERR="$TMP_DIR/cold.err"
T0="$(now_ms)"
run_submit_capture "$COLD_OUT" "$COLD_ERR"
T1="$(now_ms)"
COLD_WALL_MS=$((T1 - T0))
COLD_EXEC_MS="$(extract_exec_ms "$COLD_OUT")"
COLD_SYNC="$(extract_sync_summary "$COLD_ERR")"
WORKER_USED="$(extract_worker "$COLD_OUT")"

printf '\n==> [3/3] Second remote run (warm target/ reuse) in workspace "%s"...\n' "$WORKSPACE"
WARM_OUT="$TMP_DIR/warm.out"
WARM_ERR="$TMP_DIR/warm.err"
T2="$(now_ms)"
run_submit_capture "$WARM_OUT" "$WARM_ERR"
T3="$(now_ms)"
WARM_WALL_MS=$((T3 - T2))
WARM_EXEC_MS="$(extract_exec_ms "$WARM_OUT")"
WARM_SYNC="$(extract_sync_summary "$WARM_ERR")"
WARM_WORKER="$(extract_worker "$WARM_OUT")"
if [ "$WORKER_USED" = "unknown" ] && [ "$WARM_WORKER" != "unknown" ]; then
  WORKER_USED="$WARM_WORKER"
fi

LOCAL_SUMMARY="skipped (pass --compare to measure)"
if [ "$COMPARE" -eq 1 ]; then
  if ! command -v cargo >/dev/null 2>&1; then
    die "--compare requested, but 'cargo' was not found on PATH"
  fi
  printf '\n==> [compare] Running local baseline:'
  printf ' %s' "${REMOTE_CMD[@]}"
  printf '...\n'
  TL0="$(now_ms)"
  "${REMOTE_CMD[@]}"
  TL1="$(now_ms)"
  LOCAL_SUMMARY="$(format_ms $((TL1 - TL0)))"
fi

COLD_LABEL="$(format_ms "$COLD_WALL_MS")"
if [ -n "$COLD_EXEC_MS" ]; then
  COLD_LABEL="${COLD_LABEL} (remote exec $(format_ms "$COLD_EXEC_MS"))"
fi
WARM_LABEL="$(format_ms "$WARM_WALL_MS")"
if [ -n "$WARM_EXEC_MS" ]; then
  WARM_LABEL="${WARM_LABEL} (remote exec $(format_ms "$WARM_EXEC_MS"))"
fi

printf '\n--- OxideSwarm demo summary ---\n'
printf 'Worker:             %s\n' "$WORKER_USED"
printf 'First run (cold):   %s\n' "$COLD_LABEL"
printf 'Second run (warm):  %s\n' "$WARM_LABEL"
printf 'Local baseline:     %s\n' "$LOCAL_SUMMARY"
printf 'Bytes synced:       %s -> %s\n' "$COLD_SYNC" "$WARM_SYNC"
