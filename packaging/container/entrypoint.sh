#!/bin/sh
set -eu

# Auto-wire a mounted Docker/container secret when OXIDESWARM_SECRET_FILE is not set.
if [ -z "${OXIDESWARM_SECRET_FILE:-}" ] && [ -r /run/secrets/cluster.secret ]; then
    OXIDESWARM_SECRET_FILE=/run/secrets/cluster.secret
    export OXIDESWARM_SECRET_FILE
fi

# Ensure writable state/sandbox directories preserve 0700 permissions (worker sandbox check requires 0700).
for dir in /var/lib/oxideswarm/.oxideswarm /var/lib/oxideswarm/state /var/lib/oxideswarm/sandboxes; do
    if [ -d "$dir" ] && [ -w "$dir" ]; then
        chmod 0700 "$dir" 2>/dev/null || true
    fi
done

if [ "${1:-}" = "healthcheck" ]; then
    exec /usr/local/bin/oxideswarm status --master "127.0.0.1:${OXIDESWARM_PORT:-8088}" --json >/dev/null
fi

exec /usr/local/bin/oxideswarm "$@"
