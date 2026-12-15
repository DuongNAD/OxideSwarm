#!/bin/bash
# OxideSwarm USB installer for macOS and Linux (kit format v0, design 0053 prototype).
#
# Installs the worker for the current user from this USB stick, joins the cluster with the kit's
# join token, starts the worker, and starts it again at every login. Nothing outside the install
# folder is changed except the per-user autostart entry. The user's own ~/.oxideswarm is never
# read or written: the installed worker keeps its state in <install folder>/home.
#
#   bash install.sh [--name NAME] [--install-root DIR] [--no-autostart] [--workspaces|--no-workspaces] [--isolation off|fs]
#                   [--gpu|--no-gpu] [--slots N] [--update] [--offline]
#
# --slots N sets how many tasks the worker runs at once. Without it the installer uses the logical
# processors of the performance cores, at most half of all processors (USB-4).
#
# --update (what "Update OxideSwarm.command" runs) updates an existing install in place: when online,
# it tries `oxideswarm update` first (ed25519-signed SHA256SUMS, never a downgrade) and falls back
# to the stick's verified archive when offline or updating a pre-0.4.9 binary (--offline skips the
# network check). It keeps its folder, name, GPU choice, isolation, cluster membership and start at
# login, asks nothing, does not join again, and restarts the worker.
#
# Compatible with bash 3.2 (macOS /bin/bash).
set -eu

KIT_DIR=$(cd "$(dirname "$0")" && pwd)
NAME=""
ROOT=""
ROOT_EXPLICIT=0
AUTOSTART=1
WORKSPACES=1
WORKSPACES_EXPLICIT=0
GPU=""
GPU_EXPLICIT=0
UPDATE=0
OFFLINE=0
ISOLATION=""
EXPLICIT_ISOLATION=0
ISO_SET_BY_FLAG=0
SLOTS_SET=""

INSTALL_LOG_ACTIVE=""
INSTALL_LOG_TMP=$(mktemp "${TMPDIR:-/tmp}/oxideswarm-usb-install.XXXXXX" 2>/dev/null || true)
TMP=""
FRESH_INSTALL=0
PREEXISTING_ROOT=0
ROLLBACK_ARMED=0
CREATED_AUTOSTART_MAC=0
CREATED_AUTOSTART_SYS=0
CREATED_AUTOSTART_XDG=""
IS_V1_KIT=0
KIT_VERSION=""
KIT_WORKSPACES=""
KIT_HAS_WORKER=1
KIT_HAS_CLIENT=1
# Set once the worker is started: a rollback then keeps <folder>/logs, so the log a failed start
# points to still exists (BUG-31).
KEEP_LOGS=0

log_append() {
  if [ -n "$INSTALL_LOG_ACTIVE" ]; then
    printf '%s\n' "$*" >> "$INSTALL_LOG_ACTIVE" 2>/dev/null || true
  elif [ -n "$INSTALL_LOG_TMP" ]; then
    printf '%s\n' "$*" >> "$INSTALL_LOG_TMP" 2>/dev/null || true
  fi
}

say() {
  printf '%s\n' "$*"
  log_append "$*"
}

rollback_fresh_install() {
  [ "$ROLLBACK_ARMED" = 1 ] || return 0
  ROLLBACK_ARMED=0
  [ "$FRESH_INSTALL" = 1 ] || return 0
  if [ -n "${RUN_DIR:-}" ]; then
    _rb_pid=$(read_valid_pid "$RUN_DIR/worker.pid" 2>/dev/null || true)
    if [ -n "$_rb_pid" ]; then
      case "$(ps -ww -p "$_rb_pid" -o command= 2>/dev/null || true)" in
        *"${ROOT:-}/bin/oxideswarm "*) kill "$_rb_pid" 2>/dev/null || true ;;
      esac
    fi
  fi
  if [ "$CREATED_AUTOSTART_MAC" = 1 ]; then
    launchctl bootout "gui/$(id -u)/com.oxideswarm.usb-worker" 2>/dev/null || true
    rm -f "$HOME/Library/LaunchAgents/com.oxideswarm.usb-worker.plist"
  fi
  if [ "$CREATED_AUTOSTART_SYS" = 1 ] && command -v systemctl >/dev/null 2>&1; then
    systemctl --user disable --now oxideswarm-usb-worker.service 2>/dev/null || true
    rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/oxideswarm-usb-worker.service"
    systemctl --user daemon-reload 2>/dev/null || true
  fi
  if [ -n "$CREATED_AUTOSTART_XDG" ]; then
    rm -f "$CREATED_AUTOSTART_XDG"
  fi
  if [ -n "${ROOT:-}" ] && [ -d "$ROOT" ]; then
    cd "${TMPDIR:-/tmp}" 2>/dev/null || cd / || true
    # After a failed worker start the logs stay, so the error can name them (BUG-31).
    _keep_logs=0
    if [ "$KEEP_LOGS" = 1 ] && [ -d "$ROOT/logs" ] && [ ! -L "$ROOT/logs" ]; then _keep_logs=1; fi
    if [ "$PREEXISTING_ROOT" = 0 ] && [ "$_keep_logs" = 0 ]; then
      rm -rf "$ROOT"
    elif [ "$PREEXISTING_ROOT" = 0 ]; then
      for _entry in "$ROOT"/* "$ROOT"/.[!.]* "$ROOT"/..?*; do
        { [ -e "$_entry" ] || [ -L "$_entry" ]; } || continue
        [ "$_entry" = "$ROOT/logs" ] && continue
        rm -rf "$_entry"
      done
    else
      rm -f "$ROOT/kit-install.conf" "$ROOT/start-worker.sh"
      rm -rf "${ROOT:?}/bin" "${ROOT:?}/home" "${ROOT:?}/run" "${ROOT:?}/workspaces"
      [ "$_keep_logs" = 1 ] || rm -rf "${ROOT:?}/logs"
    fi
    if [ "$_keep_logs" = 1 ]; then
      printf 'The logs of this attempt stay in %s; delete that folder when you no longer need them.\n' "$ROOT/logs" >&2
    fi
  fi
}

cleanup_on_exit() {
  if [ -n "$TMP" ] && [ -d "$TMP" ]; then rm -rf "$TMP"; fi
  if [ "$ROLLBACK_ARMED" = 1 ]; then rollback_fresh_install; fi
  if [ -n "$INSTALL_LOG_TMP" ] && [ -f "$INSTALL_LOG_TMP" ]; then rm -f "$INSTALL_LOG_TMP"; fi
}
trap cleanup_on_exit EXIT

fail_code() {
  _fc=$1
  shift
  log_append "ERROR: $*"
  printf 'ERROR: %s\n' "$*" >&2
  rollback_fresh_install
  exit "$_fc"
}

fail() {
  fail_code 1 "$@"
}

xml_escape() {
  printf '%s\n' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' -e 's/"/\&quot;/g' -e "s/'/\&apos;/g"
}

refuse_symlink() {
  if [ -L "$1" ]; then
    fail "refusing symlink path: $1"
  fi
}

read_valid_pid() {
  _pid_file=$1
  [ -f "$_pid_file" ] && [ ! -L "$_pid_file" ] || return 1
  _pid_val=$(tr -d ' \t\r\n' < "$_pid_file" 2>/dev/null || true)
  case "$_pid_val" in
    ''|0*|*[!0-9]*) return 1 ;;
    *) { [ "${#_pid_val}" -le 9 ] && [ "$_pid_val" -gt 1 ]; } || return 1 ;;
  esac
  printf '%s\n' "$_pid_val"
}

validate_tar_archive() {
  _arch=$1
  _list_paths=$(tar -tzf "$_arch" 2>/dev/null) || fail "cannot list archive $_arch"
  if printf '%s\n' "$_list_paths" | awk '
    { sub(/\r$/, "") }
    /^\/|^[A-Za-z]:/ { bad = 1 }
    /(^|\/)\.\.(\/|$)/ { bad = 1 }
    END { exit !bad }'; then
    fail "refusing archive $_arch: unsafe member path"
  fi
  _list_verbose=$(tar -tvzf "$_arch" 2>/dev/null) || fail "cannot inspect archive $_arch"
  if printf '%s\n' "$_list_verbose" | awk '
    /^[lhcbp]/ { bad = 1 }
    END { exit !bad }'; then
    fail "refusing archive $_arch: contains symlink, hardlink, or special file"
  fi
}

while [ $# -gt 0 ]; do
  case "$1" in
    --name)
      [ $# -ge 2 ] || fail "--name needs a value"
      case "$2" in
        ''|*[!A-Za-z0-9_.-]*) fail "invalid --name '$2': use only letters, digits, '.', '_' and '-'" ;;
      esac
      NAME=$2; shift ;;
    --install-root)
      [ $# -ge 2 ] || fail "--install-root needs a value"
      [ -n "$2" ] || fail "--install-root cannot be empty"
      ROOT=$2; ROOT_EXPLICIT=1; shift ;;
    --no-autostart) AUTOSTART=0 ;;
    --no-workspaces) [ "$WORKSPACES_EXPLICIT" = 1 ] && [ "$WORKSPACES" = 1 ] && fail "--workspaces and --no-workspaces cannot be used together"; WORKSPACES=0; WORKSPACES_EXPLICIT=1 ;;
    --workspaces) [ "$WORKSPACES_EXPLICIT" = 1 ] && [ "$WORKSPACES" = 0 ] && fail "--workspaces and --no-workspaces cannot be used together"; WORKSPACES=1; WORKSPACES_EXPLICIT=1 ;;
    --update) UPDATE=1 ;;
    --offline) OFFLINE=1 ;;
    --gpu) [ "$GPU" = 0 ] && fail "--gpu and --no-gpu cannot be used together"; GPU=1; GPU_EXPLICIT=1 ;;
    --no-gpu) [ "$GPU" = 1 ] && fail "--gpu and --no-gpu cannot be used together"; GPU=0; GPU_EXPLICIT=1 ;;
    --isolation)
      [ $# -ge 2 ] || fail "--isolation needs a value (off or fs)"
      case "$2" in
        off|fs) ISOLATION=$2; EXPLICIT_ISOLATION=1; ISO_SET_BY_FLAG=1 ;;
        *) fail "--isolation must be off or fs (got: $2)" ;;
      esac
      shift ;;
    --slots)
      [ $# -ge 2 ] || fail "--slots needs a number from 1 to 256"
      case "$2" in
        ''|*[!0-9]*) fail "--slots needs a number from 1 to 256 (got: $2)" ;;
      esac
      { [ "$2" -ge 1 ] && [ "$2" -le 256 ]; } || fail "--slots needs a number from 1 to 256 (got: $2)"
      SLOTS_SET=$2
      shift ;;
    -h|--help) sed -n '2,19p' "$0"; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
  shift
done

OS=$(uname -s)
ARCH=$(uname -m)
case "$OS/$ARCH" in
  Darwin/arm64) TARGET=aarch64-apple-darwin ;;
  Darwin/x86_64) TARGET=x86_64-apple-darwin ;;
  Linux/x86_64) TARGET=x86_64-unknown-linux-gnu ;;
  *) fail "this kit has no build for $OS/$ARCH" ;;
esac

if [ "$ROOT_EXPLICIT" = 0 ] && [ -z "$ROOT" ]; then
  if [ "$OS" = Darwin ]; then
    ROOT="$HOME/Library/Application Support/OxideSwarm"
  else
    ROOT="${XDG_DATA_HOME:-$HOME/.local/share}/oxideswarm"
  fi
fi
while [ "$ROOT" != "/" ] && [ "${ROOT%/}" != "$ROOT" ]; do
  ROOT=${ROOT%/}
done
case "$ROOT" in
  ""|"/"|"."|"..") fail "refusing unsafe install root: ${ROOT:-<empty>}" ;;
esac
refuse_symlink "$ROOT"

INVITE_FILE="$KIT_DIR/invite.oxs"
KIT_JSON="$KIT_DIR/kit.json"
if [ -f "$INVITE_FILE" ]; then
  IS_V1_KIT=1
  [ -f "$KIT_JSON" ] || fail "kit.json is missing from this v1 kit"
fi
if [ -f "$KIT_JSON" ]; then
  _flat_json=$(tr '\r\n' '  ' < "$KIT_JSON")
  _kit_format=$(printf '%s\n' "$_flat_json" | awk '{ if (match($0, /"kit_format"[[:space:]]*:[[:space:]]*[0-9]+/)) { s=substr($0,RSTART,RLENGTH); sub(/^.*:[[:space:]]*/, "", s); print s } }')
  if [ "$IS_V1_KIT" = 1 ]; then
    [ "$_kit_format" = "1" ] || fail "unsupported kit_format '$_kit_format' in kit.json (expected 1)"
  else
    case "$_kit_format" in
      0|1) ;;
      *) fail "unsupported kit_format '$_kit_format' in kit.json (expected 0 or 1)" ;;
    esac
  fi
  KIT_VERSION=$(printf '%s\n' "$_flat_json" | awk '{ if (match($0, /"version"[[:space:]]*:[[:space:]]*"[^"]*"/)) { s=substr($0,RSTART,RLENGTH); sub(/^.*:[[:space:]]*"/, "", s); sub(/"$/, "", s); print s } }')
  case "$KIT_VERSION" in
    ''|*..*|*/*|*\\*|*[!A-Za-z0-9.+_-]*) fail "invalid version '$KIT_VERSION' in kit.json" ;;
  esac
  _ws_raw=$(printf '%s\n' "$_flat_json" | awk '{ if (match($0, /"workspaces"[[:space:]]*:[[:space:]]*(true|false)/)) { s=substr($0,RSTART,RLENGTH); sub(/^.*:[[:space:]]*/, "", s); print s } }')
  case "$_ws_raw" in
    true) KIT_WORKSPACES=1 ;;
    false) KIT_WORKSPACES=0 ;;
    *) KIT_WORKSPACES="" ;;
  esac
  _roles_raw=$(printf '%s\n' "$_flat_json" | awk '{ if (match($0, /"roles"[[:space:]]*:[[:space:]]*\[[^]]*\]/)) { print substr($0,RSTART,RLENGTH) } }')
  [ -n "$_roles_raw" ] || fail "kit.json is missing roles"
  if printf '%s\n' "$_roles_raw" | grep -q '"worker"'; then KIT_HAS_WORKER=1; else KIT_HAS_WORKER=0; fi
  if printf '%s\n' "$_roles_raw" | grep -q '"client"'; then KIT_HAS_CLIENT=1; else KIT_HAS_CLIENT=0; fi
  [ "$KIT_HAS_WORKER" = 1 ] || [ "$KIT_HAS_CLIENT" = 1 ] || fail "kit.json roles lists neither worker nor client"
fi
[ "$UPDATE" = 1 ] || [ "$IS_V1_KIT" = 1 ] || [ -f "$KIT_DIR/join.token" ] || fail "join.token (or invite.oxs) is missing from the kit"
# A kit made with make_kit.sh --no-autostart is meant for a trial on someone else's machine.
[ -f "$KIT_DIR/no-autostart" ] && AUTOSTART=0
if [ "$IS_V1_KIT" = 1 ] && [ "$UPDATE" = 0 ] && [ "$WORKSPACES_EXPLICIT" = 0 ] && [ -n "$KIT_WORKSPACES" ]; then
  WORKSPACES=$KIT_WORKSPACES
fi
if [ "$KIT_HAS_WORKER" = 0 ]; then
  GPU=0
fi
if [ -z "$ISOLATION" ]; then
  if [ -f "$KIT_DIR/isolation" ]; then
    BAKED_ISO=$(tr -d ' \r\n\t' < "$KIT_DIR/isolation")
    case "$BAKED_ISO" in
      off|fs) ISOLATION=$BAKED_ISO; EXPLICIT_ISOLATION=1 ;;
      *) fail "the kit's isolation file holds '$BAKED_ISO' (expected 'off' or 'fs')" ;;
    esac
  else
    ISOLATION=fs
  fi
fi
[ "$UPDATE" = 1 ] || [ -f "$KIT_DIR/archives/SHA256SUMS" ] || fail "archives/SHA256SUMS is missing from the kit"

PLIST="$HOME/Library/LaunchAgents/com.oxideswarm.usb-worker.plist"
UNIT="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/oxideswarm-usb-worker.service"
XDG_DESKTOP="${XDG_CONFIG_HOME:-$HOME/.config}/autostart/oxideswarm-usb-worker.desktop"
# Whether this install's worker is started at login now (a LaunchAgent, systemd user unit, or
# XDG autostart entry that runs this install's binary/launcher).
has_autostart() {
  _bin_xml=$(xml_escape "$ROOT/bin/oxideswarm")
  { [ -f "$PLIST" ] && [ ! -L "$PLIST" ] && { grep -qF "$_bin_xml" "$PLIST" || grep -qF "$ROOT/bin/oxideswarm" "$PLIST"; }; } ||
    { [ -f "$UNIT" ] && [ ! -L "$UNIT" ] && grep -qF "$ROOT/bin/oxideswarm" "$UNIT"; } ||
    { [ -f "$XDG_DESKTOP" ] && [ ! -L "$XDG_DESKTOP" ] && grep -qF "$ROOT/start-worker.sh" "$XDG_DESKTOP"; }
}
INSTALLED_GPU=""
EXPLICIT_FLAVOUR_SWITCH=0
if [ "$UPDATE" = 1 ]; then
  [ -x "$ROOT/bin/oxideswarm" ] || fail "there is no OxideSwarm from a USB kit in $ROOT; run the installer first"
  # Its settings: kit-install.conf (written since the update mode exists), else what is on disk.
  if [ -f "$ROOT/kit-install.conf" ]; then
    while IFS='=' read -r key value; do
      case "$key" in
        name) [ -n "$NAME" ] || NAME=$value ;;
        gpu)
          case "$value" in 0|1) INSTALLED_GPU=$value ;; esac
          [ -n "$GPU" ] || case "$value" in 0|1) GPU=$value ;; esac ;;
        workspaces) [ "$WORKSPACES_EXPLICIT" = 1 ] || case "$value" in 0|1) WORKSPACES=$value ;; esac ;;
        worker) [ "$IS_V1_KIT" = 1 ] || case "$value" in 0|1) KIT_HAS_WORKER=$value ;; esac ;;
        client) [ "$IS_V1_KIT" = 1 ] || case "$value" in 0|1) KIT_HAS_CLIENT=$value ;; esac ;;
        # The isolation the worker ran with is kept, and an update never weakens it silently.
        isolation) [ "$ISO_SET_BY_FLAG" = 1 ] || case "$value" in off|fs) ISOLATION=$value; EXPLICIT_ISOLATION=1 ;; esac ;;
        # Slots chosen with --slots at install time are kept; an automatic choice is made again.
        slots) [ -n "$SLOTS_SET" ] || case "$value" in ''|*[!0-9]*) ;; *) [ "$value" -ge 1 ] && [ "$value" -le 256 ] && SLOTS_SET=$value ;; esac ;;
      esac
    done < "$ROOT/kit-install.conf"
  fi
  if [ "$GPU_EXPLICIT" = 1 ] && [ -n "$INSTALLED_GPU" ] && [ "$GPU" != "$INSTALLED_GPU" ]; then
    EXPLICIT_FLAVOUR_SWITCH=1
  fi
  if [ -z "$NAME" ]; then
    ID_FILE=$(ls -t "$ROOT"/home/worker_id.* 2>/dev/null | head -n 1 || true)
    [ -n "$ID_FILE" ] && NAME=${ID_FILE##*/worker_id.}
  fi
  case "$NAME" in *[!A-Za-z0-9_.-]*) NAME="" ;; esac
  # The start at login stays as it is.
  if has_autostart; then AUTOSTART=1; else AUTOSTART=0; fi
fi

ARCHIVE=""
if [ "$IS_V1_KIT" = 1 ] && [ -n "$KIT_VERSION" ] && [ -f "$KIT_DIR/archives/oxideswarm-$KIT_VERSION-$TARGET.tar.gz" ]; then
  ARCHIVE="$KIT_DIR/archives/oxideswarm-$KIT_VERSION-$TARGET.tar.gz"
else
  for f in "$KIT_DIR"/archives/oxideswarm-*-"$TARGET".tar.gz; do
    [ -f "$f" ] && ARCHIVE=$f
  done
fi
[ "$UPDATE" = 1 ] || [ -f "$ARCHIVE" ] || fail "no archive for $TARGET in $KIT_DIR/archives"
# A kit made with make_kit.sh --gpu also holds the gpu-wgpu build, which uses this machine's GPU
# when it finds one. It is installed only when the person at the keyboard agrees (or --gpu).
GPU_ARCHIVE=""
if [ "$IS_V1_KIT" = 1 ] && [ -n "$KIT_VERSION" ] && [ -f "$KIT_DIR/archives/oxideswarm-$KIT_VERSION-$TARGET-gpu.tar.gz" ]; then
  GPU_ARCHIVE="$KIT_DIR/archives/oxideswarm-$KIT_VERSION-$TARGET-gpu.tar.gz"
else
  for f in "$KIT_DIR"/archives/oxideswarm-*-"$TARGET"-gpu.tar.gz; do
    [ -f "$f" ] && GPU_ARCHIVE=$f
  done
fi
if [ "$UPDATE" = 0 ] && [ "$GPU" = 1 ] && [ -z "$GPU_ARCHIVE" ]; then
  fail "this kit has no GPU build for $TARGET (make it with make_kit.sh --gpu)"
fi

if [ "$UPDATE" = 1 ]; then say "OxideSwarm USB installer (update)"; else say "OxideSwarm USB installer"; fi
say "  system:  $OS $ARCH ($TARGET)"
say "  folder:  $ROOT"

if [ -n "$GPU_ARCHIVE" ] && [ -z "$GPU" ]; then
  GPU=0
  if [ -t 0 ]; then
    printf "Let the cluster use this computer's GPU as well? [Y/n] "
    read -r answer || answer=n
    case "$answer" in [Nn]*) ;; *) GPU=1 ;; esac
  fi
fi
if [ -n "$GPU_ARCHIVE" ] && [ "$GPU" = 1 ]; then
  ARCHIVE=$GPU_ARCHIVE
  say "  gpu:     yes (GPU build; the worker offers the GPU it finds)"
elif [ -n "$GPU_ARCHIVE" ]; then
  say "  gpu:     no (CPU build; run the installer with --gpu to change that)"
fi
ARCHIVE_NAME=""
[ -n "$ARCHIVE" ] && ARCHIVE_NAME=$(basename "$ARCHIVE")

# 1. Check the archive against the kit's SHA256SUMS (and online release SHA256SUMS when
#    configured or reachable).
lookup_sum_entry() {
  _sums_file=$1
  _target_name=$2
  awk -v n="$_target_name" '
    { sub(/\r$/, "") }
    /^[[:space:]]*(#|$)/ { next }
    {
      h = $1
      f = $2
      sub(/^\*/, "", f)
      if (f == n && length(h) == 64 && h ~ /^[0-9a-fA-F]+$/) {
        lh = tolower(h)
        if (found && lh != prev) {
          print "CONFLICT"
          conflict = 1
          exit 0
        }
        found = 1
        prev = lh
      }
    }
    END { if (!conflict && found) print prev }' "$_sums_file"
}

verify_online_sums() {
  _v_name=$1
  _v_expected=$2
  _online_url=${OXIDESWARM_USB_ONLINE_SUMS_URL:-}
  _strict=0
  case "$_online_url" in
    off|OFF|0|none|NONE)
      say "  online:  skipped (OXIDESWARM_USB_ONLINE_SUMS_URL=off)"
      return 0 ;;
    '')
      [ "$IS_V1_KIT" = 1 ] && [ -n "$KIT_VERSION" ] || return 0
      _online_url="https://github.com/DuongNAD/OxideSwarm/releases/download/v${KIT_VERSION}/SHA256SUMS"
      _strict=0 ;;
    *)
      _strict=1 ;;
  esac

  _online_tmp=$(mktemp "${TMPDIR:-/tmp}/oxideswarm-online-sums.XXXXXX")
  _fetched=0
  case "$_online_url" in
    file://localhost/*)
      _local_sums=${_online_url#file://localhost}
      if [ -f "$_local_sums" ] && [ ! -L "$_local_sums" ]; then
        cp "$_local_sums" "$_online_tmp" 2>/dev/null && _fetched=1
      fi
      [ "$_fetched" = 1 ] || { rm -f "$_online_tmp"; fail "cannot read online SHA256SUMS from $_online_url"; } ;;
    file:///*)
      _local_sums=${_online_url#file://}
      if [ -f "$_local_sums" ] && [ ! -L "$_local_sums" ]; then
        cp "$_local_sums" "$_online_tmp" 2>/dev/null && _fetched=1
      fi
      [ "$_fetched" = 1 ] || { rm -f "$_online_tmp"; fail "cannot read online SHA256SUMS from $_online_url"; } ;;
    https://*)
      case "$_online_url" in
        https://*:*@*|https://*@*)
          rm -f "$_online_tmp"
          fail "refusing online SHA256SUMS URL with embedded credentials" ;;
      esac
      if command -v curl >/dev/null 2>&1; then
        if curl -fsSL --proto =https --proto-redir =https --tlsv1.2 --connect-timeout 5 --max-time 12 -o "$_online_tmp" "$_online_url" 2>/dev/null; then
          _fetched=1
        fi
      fi
      if [ "$_fetched" != 1 ]; then
        rm -f "$_online_tmp"
        if [ "$_strict" = 1 ]; then
          fail "could not fetch online SHA256SUMS from $_online_url"
        else
          say "  online:  unavailable (offline or unreleased v$KIT_VERSION); relying on stick SHA256SUMS"
          return 0
        fi
      fi ;;
    *)
      rm -f "$_online_tmp"
      fail "refusing online SHA256SUMS URL '$_online_url': only https:// or file:// is allowed" ;;
  esac

  _online_expected=$(lookup_sum_entry "$_online_tmp" "$_v_name")
  rm -f "$_online_tmp"
  [ "$_online_expected" != "CONFLICT" ] || fail "conflicting entries for $_v_name in online SHA256SUMS"
  [ -n "$_online_expected" ] || fail "$_v_name is not listed in online SHA256SUMS"
  [ "$_online_expected" = "$_v_expected" ] || fail "online SHA256SUMS mismatch for $_v_name (stick $_v_expected vs online $_online_expected); refusing tampered kit"
  say "  online:  $_v_name matches online SHA256SUMS"
}

verify_stick_archive() {
  if [ "$GPU" = 1 ] && [ -z "$GPU_ARCHIVE" ]; then
    [ "$UPDATE" = 1 ] && fail "this install uses the GPU build, which this kit lacks; update from a kit made with make_kit.sh --gpu, or add --no-gpu"
    fail "this kit has no GPU build for $TARGET (make it with make_kit.sh --gpu)"
  fi
  [ -f "$KIT_DIR/archives/SHA256SUMS" ] || fail "archives/SHA256SUMS is missing from the kit"
  [ -f "$ARCHIVE" ] || fail "no archive for $TARGET in $KIT_DIR/archives"
  ARCHIVE_NAME=$(basename "$ARCHIVE")
  EXPECTED=$(lookup_sum_entry "$KIT_DIR/archives/SHA256SUMS" "$ARCHIVE_NAME")
  [ "$EXPECTED" != "CONFLICT" ] || fail "conflicting SHA256SUMS entries for $ARCHIVE_NAME"
  [ -n "$EXPECTED" ] || fail "$ARCHIVE_NAME is not listed in SHA256SUMS"
  if command -v shasum >/dev/null 2>&1; then
    ACTUAL=$(shasum -a 256 "$ARCHIVE" | awk '{print tolower($1)}')
  else
    ACTUAL=$(sha256sum "$ARCHIVE" | awk '{print tolower($1)}')
  fi
  [ "$EXPECTED" = "$ACTUAL" ] || fail "checksum mismatch for $ARCHIVE_NAME: the copy on the stick is damaged"
  say "  archive: $ARCHIVE_NAME (checksum OK)"
  verify_online_sums "$ARCHIVE_NAME" "$EXPECTED"
}

if [ "$UPDATE" = 0 ]; then
  verify_stick_archive
fi

stop_tracked_worker() {
  # Stop the worker this install's start-at-login entry or PID file keeps alive.
  if has_autostart; then
    if [ "$OS" = Darwin ]; then
      launchctl bootout "gui/$(id -u)/com.oxideswarm.usb-worker" 2>/dev/null || true
    else
      if command -v systemctl >/dev/null 2>&1; then
        systemctl --user stop oxideswarm-usb-worker.service 2>/dev/null || true
      fi
    fi
  fi
  if [ -f "$RUN_DIR/worker.pid" ]; then
    _old_pid=$(read_valid_pid "$RUN_DIR/worker.pid" 2>/dev/null || true)
    # A PID file can outlive a reboot, and its number then names another process: only one that runs
    # this install's binary is stopped.
    if [ -n "$_old_pid" ]; then
      case "$(ps -ww -p "$_old_pid" -o command= 2>/dev/null || true)" in
        *"$BIN_DIR/oxideswarm "*) ;;
        *) _old_pid="" ;;
      esac
    fi
    if [ -n "$_old_pid" ] && kill -0 "$_old_pid" 2>/dev/null; then
      say "  stopping the worker started earlier (PID $_old_pid)"
      kill "$_old_pid" 2>/dev/null || true
      sleep 2
    fi
    [ -L "$RUN_DIR/worker.pid" ] || rm -f "$RUN_DIR/worker.pid"
  fi
}

# 2. Prepare folders and log.
BIN_DIR="$ROOT/bin"
STATE="$ROOT/home"
RUN_DIR="$ROOT/run"
LOG_DIR="$ROOT/logs"
refuse_symlink "$BIN_DIR"
refuse_symlink "$STATE"
refuse_symlink "$RUN_DIR"
refuse_symlink "$LOG_DIR"
if [ -d "$ROOT" ]; then PREEXISTING_ROOT=1; fi
if [ "$UPDATE" != 1 ] && [ ! -e "$BIN_DIR/oxideswarm" ] && [ ! -e "$STATE/node.key" ] && [ ! -e "$STATE/cluster.secret" ]; then
  FRESH_INSTALL=1
  ROLLBACK_ARMED=1
fi
mkdir -p "$BIN_DIR" "$STATE" "$RUN_DIR" "$LOG_DIR"
chmod 700 "$STATE"
# The logs can outlive a rolled-back install (BUG-31), so they are this user's only.
chmod 700 "$LOG_DIR" 2>/dev/null || true
INSTALL_LOG_ACTIVE="$LOG_DIR/install.log"
refuse_symlink "$INSTALL_LOG_ACTIVE"
{
  printf '=== OxideSwarm USB installer run (%s) ===\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date)"
  if [ -n "$INSTALL_LOG_TMP" ] && [ -f "$INSTALL_LOG_TMP" ]; then
    cat "$INSTALL_LOG_TMP"
    rm -f "$INSTALL_LOG_TMP"
    INSTALL_LOG_TMP=""
  fi
} >> "$INSTALL_LOG_ACTIVE" 2>/dev/null || true
chmod 600 "$INSTALL_LOG_ACTIVE" 2>/dev/null || true

# UPD-1c (design 0118): on --update, try `oxideswarm update` over the network first unless
# --offline or OXIDESWARM_USB_ONLINE_UPDATE=off is set (or GPU flavour is explicitly switched).
# Exit codes: 0=up-to-date (JSON), 10=update available, 20=offline/network, 2=pre-0.4.9 binary,
# 21=verification failure (FAIL CLOSED with exit 21, never fall back to the stick archive).
UPDATED_ONLINE=0
ONLINE_ALREADY_CURRENT=0
ONLINE_OPT_OUT=0
if [ "$OFFLINE" = 1 ]; then ONLINE_OPT_OUT=1; fi
case "${OXIDESWARM_USB_ONLINE_UPDATE:-}" in
  off|OFF|0|none|NONE) ONLINE_OPT_OUT=1 ;;
esac
if [ "$UPDATE" = 1 ] && [ "$ONLINE_OPT_OUT" = 0 ] && [ "$EXPLICIT_FLAVOUR_SWITCH" = 0 ]; then
  _chk_rc=0
  _chk_out=$(OXIDESWARM_HOME="$STATE" RUST_LOG=off "$BIN_DIR/oxideswarm" update --check --json 2>&1) || _chk_rc=$?
  case "$_chk_rc" in
    21)
      fail_code 21 "online update verification failed (exit 21); refusing to fall back to the stick archive: $_chk_out" ;;
    0)
      _chk_trim=$(printf '%s' "$_chk_out" | tr -d ' \t\r\n')
      case "$_chk_trim" in
        \{*\"update_available\"*\})
          UPDATED_ONLINE=1
          ONLINE_ALREADY_CURRENT=1
          say "  online:  already up to date" ;;
        *)
          say "  online:  installed OxideSwarm did not return update status; falling back to the archive on this stick" ;;
      esac ;;
    10)
      say "  online:  update available; running 'oxideswarm update --yes --no-restart' ..."
      stop_tracked_worker
      _app_rc=0
      _app_out=$(OXIDESWARM_HOME="$STATE" RUST_LOG=off "$BIN_DIR/oxideswarm" update --yes --no-restart 2>&1) || _app_rc=$?
      case "$_app_rc" in
        0)
          UPDATED_ONLINE=1
          say "  online:  updated via 'oxideswarm update'" ;;
        21)
          fail_code 21 "online update verification failed (exit 21); refusing to fall back to the stick archive: $_app_out" ;;
        20)
          say "  online:  network error during download (exit 20); falling back to the archive on this stick" ;;
        2)
          say "  online:  installed OxideSwarm does not support 'update' (exit 2); falling back to the archive on this stick" ;;
        *)
          fail "online update failed (exit $_app_rc): $_app_out" ;;
      esac ;;
    20)
      say "  online:  network unavailable (exit 20); falling back to the archive on this stick" ;;
    2)
      say "  online:  installed OxideSwarm does not support 'update' yet (exit 2); falling back to the archive on this stick" ;;
    *)
      fail "online update check failed (exit $_chk_rc): $_chk_out" ;;
  esac
fi

if [ "$UPDATED_ONLINE" = 0 ]; then
  if [ "$UPDATE" = 1 ]; then
    verify_stick_archive
  fi
  stop_tracked_worker
  validate_tar_archive "$ARCHIVE"
  TMP=$(mktemp -d "${TMPDIR:-/tmp}/oxideswarm-usb.XXXXXX")
  tar -xzf "$ARCHIVE" -C "$TMP"
  SRC=$(find "$TMP" -type f -name oxideswarm | head -n 1)
  [ -n "$SRC" ] || fail "the archive holds no oxideswarm binary"
  SRC_DIR=$(dirname "$SRC")
  for b in oxideswarm rusty-grid ox-mode; do
    if [ -f "$SRC_DIR/$b" ] && [ ! -L "$SRC_DIR/$b" ]; then
      refuse_symlink "$BIN_DIR/$b"
      refuse_symlink "$BIN_DIR/$b.new"
      cp "$SRC_DIR/$b" "$BIN_DIR/$b.new"
      chmod 755 "$BIN_DIR/$b.new"
      mv -f "$BIN_DIR/$b.new" "$BIN_DIR/$b"
    fi
  done
fi
BIN="$BIN_DIR/oxideswarm"
"$BIN" --version >/dev/null 2>&1 || fail "the unpacked binary does not run on this machine"
say "  binary:  $("$BIN" --version)"

# Every command below keeps its state in $STATE and runs from $ROOT, so neither ~/.oxideswarm nor
# a rusty-grid.toml in the current folder is used.
export OXIDESWARM_HOME="$STATE"
cd "$ROOT"

# 4. Join: the token (v0) is read from stdin; the encrypted invite (v1) reads the passphrase
#    and confirmation from stdin directly. An update keeps the existing membership.
if [ "$UPDATE" = 0 ]; then
  say ""
  say "Joining the cluster ..."
  if [ "$IS_V1_KIT" = 1 ]; then
    if ! "$BIN" join --invite-file "$INVITE_FILE" --no-doctor; then
      fail "join failed (see the message above); nothing was started"
    fi
  else
    if ! "$BIN" join --no-doctor < "$KIT_DIR/join.token"; then
      fail "join failed (see the message above); nothing was started"
    fi
  fi
fi

# The worker prefers a P2P ticket that join saved in [worker] p2p_ticket. On networks where the
# machines cannot reach each other directly (school or office Wi-Fi with client isolation), the
# client checks below must use that ticket too. A ticket is an address, not a credential.
TICKET=$(awk '
  /^\[/ { in_worker = ($0 ~ /^\[worker\][[:space:]]*$/) }
  in_worker && /^[[:space:]]*p2p_ticket[[:space:]]*=/ {
    v = $0; sub(/^[^=]*=[[:space:]]*/, "", v); sub(/[[:space:]]+$/, "", v)
    if (v ~ /^'"'"'.*'"'"'$/ || v ~ /^".*"$/) v = substr(v, 2, length(v) - 2)
    print v; exit
  }' "$STATE/rusty-grid.toml" 2>/dev/null || true)
if [ -n "$TICKET" ]; then
  say "  link:    P2P ticket (the worker and the checks connect through iroh)"
fi

# 5. Worker options.
if [ -z "$NAME" ]; then
  NAME=$(hostname -s 2>/dev/null || hostname)
  NAME=$(printf '%s' "$NAME" | tr 'A-Z' 'a-z' | tr -c 'a-z0-9_-' '-' | sed 's/^-*//; s/-*$//')
  [ -n "$NAME" ] || NAME=worker
fi
if [ "$KIT_HAS_WORKER" = 1 ]; then
# A stable worker id for this machine and name in this cluster, so that a reinstall shows up as the
# same worker instead of a new one beside a disconnected old entry. It is a SHA-256 over the
# machine's own id, the name and the cluster secret (or master_key on v1 invite kits): the machine id
# never leaves the machine, and the same machine gets unrelated ids in different clusters. An existing
# id file is kept. OXIDESWARM_USB_MACHINE_ID replaces the machine id (tests).
ID_FILE="$STATE/worker_id.$NAME"
if [ ! -s "$ID_FILE" ]; then
  MACHINE_ID=${OXIDESWARM_USB_MACHINE_ID:-}
  if [ -z "$MACHINE_ID" ] && [ "$OS" = Darwin ]; then
    MACHINE_ID=$(ioreg -rd1 -c IOPlatformExpertDevice 2>/dev/null | awk -F'"' '/IOPlatformUUID/ { print $4; exit }' || true)
  fi
  if [ -z "$MACHINE_ID" ]; then
    for f in /etc/machine-id /var/lib/dbus/machine-id; do
      if [ -s "$f" ]; then MACHINE_ID=$(cat "$f"); break; fi
    done
  fi
  if [ -n "$MACHINE_ID" ]; then
    if command -v shasum >/dev/null 2>&1; then SHA="shasum -a 256"; else SHA=sha256sum; fi
    if [ -s "$STATE/cluster.secret" ]; then
      H=$({ printf 'oxideswarm-usb-worker-id-v1\n%s\n%s\n' "$MACHINE_ID" "$NAME"; cat "$STATE/cluster.secret" 2>/dev/null || true; } | $SHA | cut -c1-32)
    else
      MASTER_KEY_SEED=""
      if [ -s "$STATE/master_key" ]; then
        MASTER_KEY_SEED=$(cat "$STATE/master_key" 2>/dev/null || true)
      elif [ -f "$STATE/rusty-grid.toml" ]; then
        MASTER_KEY_SEED=$(awk '
          /^[[:space:]]*master_key[[:space:]]*=/ {
            v = $0; sub(/^[^=]*=[[:space:]]*/, "", v); sub(/[[:space:]]*(#.*)?$/, "", v)
            if (v ~ /^'"'"'.*'"'"'$/ || v ~ /^".*"$/) v = substr(v, 2, length(v) - 2)
            print v; exit
          }' "$STATE/rusty-grid.toml" 2>/dev/null || true)
      fi
      H=$({ printf 'oxideswarm-usb-worker-id-v1\n%s\n%s\n' "$MACHINE_ID" "$NAME"; if [ -n "$MASTER_KEY_SEED" ]; then printf '%s\n' "$MASTER_KEY_SEED"; fi; } | $SHA | cut -c1-32)
    fi
    # UUID version 8 (vendor-specific) with the RFC 9562 variant bits.
    VARIANT=$(printf '%x' $(( (0x$(printf '%s' "$H" | cut -c17) & 3) | 8 )))
    UUID="$(printf '%s' "$H" | cut -c1-8)-$(printf '%s' "$H" | cut -c9-12)-8$(printf '%s' "$H" | cut -c14-16)-$VARIANT$(printf '%s' "$H" | cut -c18-20)-$(printf '%s' "$H" | cut -c21-32)"
    (umask 077; printf '%s\n' "$UUID" > "$ID_FILE")
  fi
fi
# Task slots (USB-4): the logical processors of the performance cores, at most half of all
# processors and at least 1, so the machine stays responsive for its owner. A laptop chip with few
# performance cores slows down far more than linearly when every efficient core is busy too. When
# the core types cannot be read, a machine with a battery gets a quarter of its processors.
# OXIDESWARM_USB_CPU_INFO="total=N perf=N|- battery=0|1" replaces the probe (tests).
count_cpu_list() {
  n=0
  old_ifs=$IFS; IFS=,
  for part in $1; do
    case "$part" in
      *-*) a=${part%-*}; b=${part#*-}; n=$((n + b - a + 1)) ;;
      '') ;;
      *) n=$((n + 1)) ;;
    esac
  done
  IFS=$old_ifs
  printf '%s\n' "$n"
}
CPU_TOTAL=""; CPU_PERF=""; CPU_BATTERY=0
if [ -n "${OXIDESWARM_USB_CPU_INFO:-}" ]; then
  for kv in $OXIDESWARM_USB_CPU_INFO; do
    case "$kv" in
      total=*) CPU_TOTAL=${kv#total=} ;;
      perf=*) CPU_PERF=${kv#perf=} ;;
      battery=*) CPU_BATTERY=${kv#battery=} ;;
    esac
  done
elif [ "$OS" = Darwin ]; then
  CPU_TOTAL=$(sysctl -n hw.ncpu 2>/dev/null || true)
  CPU_PERF=$(sysctl -n hw.perflevel0.logicalcpu 2>/dev/null || true)
  if pmset -g batt 2>/dev/null | grep -q InternalBattery; then CPU_BATTERY=1; fi
else
  CPU_TOTAL=$(nproc 2>/dev/null || true)
  if [ -r /sys/devices/cpu_core/cpus ]; then CPU_PERF=$(count_cpu_list "$(cat /sys/devices/cpu_core/cpus)"); fi
  for b in /sys/class/power_supply/BAT*; do
    if [ -e "$b" ]; then CPU_BATTERY=1; break; fi
  done
fi
case "$CPU_TOTAL" in ''|*[!0-9]*) CPU_TOTAL=2 ;; esac
case "$CPU_PERF" in ''|*[!0-9]*) CPU_PERF="" ;; esac
[ "$CPU_TOTAL" -ge 1 ] || CPU_TOTAL=1
HALF=$((CPU_TOTAL / 2)); [ "$HALF" -ge 1 ] || HALF=1
if [ -n "$SLOTS_SET" ]; then
  SLOTS=$SLOTS_SET; SLOTS_WHY="set with --slots"
elif [ -n "$CPU_PERF" ] && [ "$CPU_PERF" -ge 1 ]; then
  SLOTS=$CPU_PERF; [ "$SLOTS" -le "$HALF" ] || SLOTS=$HALF
  SLOTS_WHY="performance cores, at most half of $CPU_TOTAL processors"
elif [ "$CPU_BATTERY" = 1 ]; then
  SLOTS=$((CPU_TOTAL / 4)); [ "$SLOTS" -ge 1 ] || SLOTS=1
  SLOTS_WHY="a quarter of $CPU_TOTAL processors on a machine with a battery"
else
  SLOTS=$HALF; SLOTS_WHY="half of $CPU_TOTAL processors"
fi
say "  slots:   $SLOTS ($SLOTS_WHY; change it with --slots N)"
WORKER_ARGS="worker --name $NAME --no-portal --max-concurrency $SLOTS"
if [ "$WORKSPACES" = 1 ] && command -v cargo >/dev/null 2>&1; then
  WORKER_ARGS="$WORKER_ARGS --workspaces"
fi
WORKER_LOG="$LOG_DIR/worker.log"
WORKER_PID=""
WORKER_STARTED_AT=0
WORKER_EXIT=""
WORKER_STOPPED_AFTER=0
start_worker() {
  # The log holds the worker's own output; it is this user's only (see step 2).
  : >> "$WORKER_LOG"
  chmod 600 "$WORKER_LOG" 2>/dev/null || true
  # shellcheck disable=SC2086
  nohup "$BIN" $WORKER_ARGS --isolation "$ISOLATION" >> "$WORKER_LOG" 2>&1 &
  WORKER_PID=$!
  echo "$WORKER_PID" > "$RUN_DIR/worker.pid"
  WORKER_STARTED_AT=$(date +%s)
}
# The checks run with RUST_LOG=off: release 0.1.x writes its informational logs to standard output,
# and iroh logs an error line when a client exits.
list_workers() {
  if [ -n "$TICKET" ]; then RUST_LOG=off "$BIN" workers --json --master "$TICKET"; else RUST_LOG=off "$BIN" workers --json; fi
}
# Whether the listing in file $1 shows this worker as connected. The JSON listing carries the real
# state; the plain listing also shows disconnected workers.
worker_listed() {
  awk -v n="$NAME" '
      /"name":/ { v = $2; gsub(/[",]/, "", v); cur = v }
      /"state:connected"/ && cur == n { found = 1 }
      END { exit !found }' "$1"
}
# Waits up to 30 s until the master lists the worker, and checks every second that the worker still
# runs (BUG-31: one check after 4 s missed a worker that stopped later). Returns 0 once it is listed,
# 1 as soon as it stopped (WORKER_EXIT holds its exit code), and 2 after 30 s.
wait_until_listed() {
  _list="$RUN_DIR/workers.json"
  _waited=0
  while [ "$_waited" -lt 30 ]; do
    list_workers > "$_list" 2>/dev/null &
    _lister=$!
    while :; do
      sleep 1
      _waited=$((_waited + 1))
      if ! kill -0 "$WORKER_PID" 2>/dev/null; then
        WORKER_STOPPED_AFTER=$(( $(date +%s) - WORKER_STARTED_AT ))
        kill "$_lister" 2>/dev/null || true
        wait "$_lister" 2>/dev/null || true
        # The worker is a child of this shell, so wait returns its exit code.
        WORKER_EXIT=0
        wait "$WORKER_PID" 2>/dev/null || WORKER_EXIT=$?
        rm -f "$_list"
        return 1
      fi
      kill -0 "$_lister" 2>/dev/null || break
      if [ "$_waited" -ge 30 ]; then
        kill "$_lister" 2>/dev/null || true
        wait "$_lister" 2>/dev/null || true
        rm -f "$_list"
        return 2
      fi
    done
    wait "$_lister" 2>/dev/null || true
    if worker_listed "$_list"; then
      rm -f "$_list"
      return 0
    fi
  done
  rm -f "$_list"
  return 2
}
# A failed start: the end of the worker's log under a header, then the error. The rollback keeps
# <folder>/logs (KEEP_LOGS), so the file the error names still exists (BUG-31).
fail_worker_start() {
  say ""
  if [ -s "$WORKER_LOG" ]; then
    say "----- last 30 lines of $WORKER_LOG -----"
    tail -n 30 "$WORKER_LOG" 2>/dev/null | sed 's/^/  /' || true
    say "----- end of $WORKER_LOG -----"
  else
    say "(the worker wrote nothing to $WORKER_LOG)"
  fi
  fail "$1; its log is kept in $WORKER_LOG"
}

# 6. Start it now; fall back to --isolation off where the OS cannot confine tasks.
#    When an online check confirmed the installed binary is already up to date and its worker is
#    still running, keep the running worker without restarting it.
KEEP_RUNNING_WORKER=0
AUTOSTART_ALREADY_ACTIVE=0
if [ "$ONLINE_ALREADY_CURRENT" = 1 ]; then
  if [ "$AUTOSTART" = 1 ]; then
    if [ "$OS" = Darwin ] && [ -f "$PLIST" ] && grep -qF "$ROOT/bin/oxideswarm" "$PLIST" \
      && command -v launchctl >/dev/null 2>&1 \
      && launchctl print "gui/$(id -u)/com.oxideswarm.usb-worker" >/dev/null 2>&1; then
      KEEP_RUNNING_WORKER=1
      AUTOSTART_ALREADY_ACTIVE=1
      say "  worker '$NAME' already running under LaunchAgent; no restart needed"
    elif [ "$OS" != Darwin ] && [ -f "$UNIT" ] && grep -qF "$ROOT/bin/oxideswarm" "$UNIT" \
      && command -v systemctl >/dev/null 2>&1 \
      && systemctl --user is-active --quiet oxideswarm-usb-worker.service 2>/dev/null; then
      KEEP_RUNNING_WORKER=1
      AUTOSTART_ALREADY_ACTIVE=1
      say "  worker '$NAME' already running under systemd user unit; no restart needed"
    fi
  fi
  if [ "$KEEP_RUNNING_WORKER" = 0 ] && [ -f "$RUN_DIR/worker.pid" ]; then
    _cur_pid=$(read_valid_pid "$RUN_DIR/worker.pid" 2>/dev/null || true)
    if [ -n "$_cur_pid" ] && kill -0 "$_cur_pid" 2>/dev/null; then
      case "$(ps -ww -p "$_cur_pid" -o command= 2>/dev/null || true)" in
        *"$BIN_DIR/oxideswarm "*)
          WORKER_PID=$_cur_pid
          KEEP_RUNNING_WORKER=1
          say "  worker '$NAME' already running (PID $WORKER_PID); no restart needed" ;;
      esac
    fi
  fi
fi
if [ "$KEEP_RUNNING_WORKER" = 0 ]; then
  say ""
  say "Starting worker '$NAME' ..."
  KEEP_LOGS=1
  start_worker

  # 7. Wait until the master lists it, watching the worker meanwhile.
  LISTED=0
  wait_until_listed || LISTED=$?
  if [ "$LISTED" = 1 ] && [ "$ISOLATION" != off ] && [ "$EXPLICIT_ISOLATION" = 0 ]; then
    say "  the worker stopped with --isolation $ISOLATION (exit code $WORKER_EXIT, see $WORKER_LOG); trying --isolation off"
    ISOLATION=off
    start_worker
    LISTED=0
    wait_until_listed || LISTED=$?
  fi
  case "$LISTED" in
    0) ;;
    1) fail_worker_start "the worker stopped $WORKER_STOPPED_AFTER s after it started (exit code $WORKER_EXIT)" ;;
    *) fail_worker_start "the worker ran for 30 s, but the master did not list it" ;;
  esac
  say "  connected (isolation: $ISOLATION)"
fi
fi
# What an update keeps: the name, the build, the workspace choice and the isolation.
GPU_USED=0
if [ "$KIT_HAS_WORKER" = 1 ]; then
  if [ "$UPDATED_ONLINE" = 1 ]; then
    [ "$GPU" = 1 ] && GPU_USED=1
  elif [ -n "$GPU_ARCHIVE" ] && [ "$ARCHIVE" = "$GPU_ARCHIVE" ]; then
    GPU_USED=1
  fi
fi
refuse_symlink "$ROOT/kit-install.conf"
printf 'name=%s\ngpu=%s\nworkspaces=%s\nisolation=%s\nslots=%s\nworker=%s\nclient=%s\n' \
  "$NAME" "$GPU_USED" "$WORKSPACES" "$ISOLATION" "$SLOTS_SET" "$KIT_HAS_WORKER" "$KIT_HAS_CLIENT" > "$ROOT/kit-install.conf"

# 8. Start at login. The running worker is handed over to the autostart entry.
if [ "$KIT_HAS_WORKER" = 1 ]; then
if [ "$AUTOSTART" = 1 ]; then
  if [ "$AUTOSTART_ALREADY_ACTIVE" = 1 ]; then
    if [ "$OS" = Darwin ]; then
      say "  autostart: LaunchAgent com.oxideswarm.usb-worker (already running; untouched)"
    else
      say "  autostart: systemd user unit oxideswarm-usb-worker (already running; untouched)"
    fi
  elif [ "$OS" = Darwin ]; then
    mkdir -p "$HOME/Library/LaunchAgents"
    refuse_symlink "$PLIST"
    _bin_xml=$(xml_escape "$BIN")
    _state_xml=$(xml_escape "$STATE")
    _root_xml=$(xml_escape "$ROOT")
    _wlog_xml=$(xml_escape "$LOG_DIR/worker.log")
    {
      printf '<?xml version="1.0" encoding="UTF-8"?>\n'
      printf '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n'
      printf '<plist version="1.0"><dict>\n'
      printf '  <key>Label</key><string>com.oxideswarm.usb-worker</string>\n'
      printf '  <key>ProgramArguments</key><array>\n'
      printf '    <string>%s</string>\n' "$_bin_xml"
      for a in $WORKER_ARGS --isolation "$ISOLATION"; do printf '    <string>%s</string>\n' "$(xml_escape "$a")"; done
      printf '  </array>\n'
      printf '  <key>EnvironmentVariables</key><dict><key>OXIDESWARM_HOME</key><string>%s</string></dict>\n' "$_state_xml"
      printf '  <key>WorkingDirectory</key><string>%s</string>\n' "$_root_xml"
      printf '  <key>RunAtLoad</key><true/>\n'
      printf '  <key>KeepAlive</key><true/>\n'
      printf '  <key>StandardOutPath</key><string>%s</string>\n' "$_wlog_xml"
      printf '  <key>StandardErrorPath</key><string>%s</string>\n' "$_wlog_xml"
      printf '</dict></plist>\n'
    } > "$PLIST"
    CREATED_AUTOSTART_MAC=1
    _ho_pid=$(read_valid_pid "$RUN_DIR/worker.pid" 2>/dev/null || true)
    if [ -n "$_ho_pid" ]; then
      case "$(ps -ww -p "$_ho_pid" -o command= 2>/dev/null || true)" in
        *"$BIN_DIR/oxideswarm "*) kill "$_ho_pid" 2>/dev/null || true ;;
      esac
    fi
    rm -f "$RUN_DIR/worker.pid"
    sleep 2
    launchctl bootout "gui/$(id -u)/com.oxideswarm.usb-worker" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" "$PLIST"
    say "  autostart: LaunchAgent com.oxideswarm.usb-worker"
  elif command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
    UNIT_DIR=$(dirname "$UNIT")
    mkdir -p "$UNIT_DIR"
    refuse_symlink "$UNIT_DIR/oxideswarm-usb-worker.service"
    {
      printf '[Unit]\nDescription=OxideSwarm worker (USB kit)\n\n[Service]\n'
      printf 'Environment=OXIDESWARM_HOME=%s\n' "$STATE"
      printf 'WorkingDirectory=%s\n' "$ROOT"
      printf 'ExecStart=%s %s --isolation %s\n' "$BIN" "$WORKER_ARGS" "$ISOLATION"
      printf 'Restart=on-failure\n\n[Install]\nWantedBy=default.target\n'
    } > "$UNIT_DIR/oxideswarm-usb-worker.service"
    CREATED_AUTOSTART_SYS=1
    _ho_pid=$(read_valid_pid "$RUN_DIR/worker.pid" 2>/dev/null || true)
    if [ -n "$_ho_pid" ]; then
      case "$(ps -ww -p "$_ho_pid" -o command= 2>/dev/null || true)" in
        *"$BIN_DIR/oxideswarm "*) kill "$_ho_pid" 2>/dev/null || true ;;
      esac
    fi
    rm -f "$RUN_DIR/worker.pid"
    sleep 2
    systemctl --user daemon-reload
    systemctl --user enable --now oxideswarm-usb-worker.service
    say "  autostart: systemd user unit oxideswarm-usb-worker"
  else
    START_SCRIPT="$ROOT/start-worker.sh"
    refuse_symlink "$START_SCRIPT"
    {
      printf '#!/bin/sh\nset -eu\n'
      printf 'ROOT_DIR=$(cd "$(dirname "$0")" && pwd)\n'
      printf 'export OXIDESWARM_HOME="$ROOT_DIR/home"\n'
      printf 'RUN_DIR="$ROOT_DIR/run"\n'
      printf 'LOG_DIR="$ROOT_DIR/logs"\n'
      printf 'mkdir -p "$RUN_DIR" "$LOG_DIR"\n'
      printf 'if [ -f "$RUN_DIR/worker.pid" ] && [ ! -L "$RUN_DIR/worker.pid" ]; then\n'
      printf '  OLD_PID=$(tr -d '"'"' \\t\\r\\n'"'"' < "$RUN_DIR/worker.pid" 2>/dev/null || true)\n'
      printf '  case "$OLD_PID" in '"'"''"'"'|0*|*[!0-9]*) OLD_PID="" ;; *) { [ "${#OLD_PID}" -le 9 ] && [ "$OLD_PID" -gt 1 ]; } || OLD_PID="" ;; esac\n'
      printf '  if [ -n "$OLD_PID" ] && kill -0 "$OLD_PID" 2>/dev/null; then\n'
      printf '    case "$(ps -ww -p "$OLD_PID" -o command= 2>/dev/null || true)" in\n'
      printf '      *"$ROOT_DIR/bin/oxideswarm "*) exit 0 ;;\n'
      printf '    esac\n'
      printf '  fi\n'
      printf 'fi\n'
      printf 'cd "$ROOT_DIR"\n'
      printf 'nohup "$ROOT_DIR/bin/oxideswarm" %s --isolation %s >> "$LOG_DIR/worker.log" 2>&1 &\n' "$WORKER_ARGS" "$ISOLATION"
      printf 'echo $! > "$RUN_DIR/worker.pid"\n'
    } > "$START_SCRIPT"
    chmod 755 "$START_SCRIPT"
    XDG_AUTO_DIR=$(dirname "$XDG_DESKTOP")
    mkdir -p "$XDG_AUTO_DIR"
    refuse_symlink "$XDG_DESKTOP"
    {
      printf '[Desktop Entry]\n'
      printf 'Type=Application\n'
      printf 'Version=1.0\n'
      printf 'Name=OxideSwarm Worker\n'
      printf 'Comment=Start OxideSwarm USB worker at login\n'
      printf 'Exec="%s"\n' "$START_SCRIPT"
      printf 'Terminal=false\n'
      printf 'X-GNOME-Autostart-enabled=true\n'
    } > "$XDG_DESKTOP"
    CREATED_AUTOSTART_XDG="$XDG_DESKTOP"
    say "  autostart: XDG entry $XDG_DESKTOP (worker PID $(cat "$RUN_DIR/worker.pid"))"
  fi
else
  say "  autostart: skipped (--no-autostart); worker PID $(cat "$RUN_DIR/worker.pid")"
fi
fi

ROLLBACK_ARMED=0

if [ "$UPDATE" = 1 ]; then
  say ""
  if [ "$KIT_HAS_WORKER" = 1 ]; then
    say "Updated. Worker '$NAME' runs $("$BIN" --version) from $ROOT."
  else
    say "Updated. Machine '$NAME' runs $("$BIN" --version) from $ROOT."
  fi
  exit 0
fi

# 9. Check the cluster.
if [ "$KIT_HAS_CLIENT" = 1 ]; then
  say ""
  say "Checking the cluster (oxideswarm doctor) ..."
  if { if [ -n "$TICKET" ]; then RUST_LOG=off "$BIN" doctor --master "$TICKET"; else RUST_LOG=off "$BIN" doctor; fi; }; then
    DOCTOR="passed"
  else
    DOCTOR="reported a problem (see above)"
  fi

  say ""
  if [ "$KIT_HAS_WORKER" = 1 ]; then
    say "Done. Worker '$NAME' is part of the cluster; the doctor check $DOCTOR."
    say "Files: $ROOT   Log: $LOG_DIR/worker.log"
  else
    say "Done. Machine '$NAME' is enrolled as a client; the doctor check $DOCTOR."
    say "Files: $ROOT   Log: $INSTALL_LOG_ACTIVE"
  fi
else
  say ""
  say "Skipping doctor check (worker-only kit; roles do not include 'client')."
  say "Done. Worker '$NAME' is part of the cluster (doctor skipped: worker-only kit)."
  say "Files: $ROOT   Log: $LOG_DIR/worker.log"
fi
say "To remove it, run uninstall from the stick."
