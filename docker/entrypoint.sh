#!/bin/bash
# Container start: makes the fingerprint on first start, then runs
# nvr-server as the user nvr. Other commands (nvr-server link,
# nvr-fingerprint ..., bash) run as given.
set -euo pipefail
STATE=/var/lib/nvr
FP=$STATE/fingerprint.json

# Runs as the user nvr (when started as root).
nvr() {
  if [ "$(id -u)" = 0 ]; then setpriv --reuid=nvr --regid=nvr --init-groups "$@"; else "$@"; fi
}

if [ "$(id -u)" = 0 ]; then
  mkdir -p "$STATE"
  # A volume from an older container or the host may be owned by root.
  [ "$(stat -c %U "$STATE")" = nvr ] || chown -R nvr:nvr "$STATE"
  chmod 700 "$STATE"
fi

case "${1:-}" in
  link) exec /opt/nvr/nvr-server link --state "$STATE" ;;
  ""|-*) ;;
  *) exec "$@" ;;
esac

if [ ! -s "$FP" ] || [ "${NVR_REGENERATE:-0}" = 1 ]; then
  args=(--os "${NVR_OS:-windows}" --out "$FP")
  [ -n "${NVR_PROXY:-}" ] && args+=("--proxy=$NVR_PROXY")
  [ "${NVR_GEOIP:-1}" = 1 ] && args+=(--geoip)
  [ -n "${NVR_LOCALE:-}" ] && args+=("--locale=$NVR_LOCALE")
  echo "nvr-entrypoint: making a browser identity (${NVR_OS:-windows}${NVR_PROXY:+, proxy $NVR_PROXY})"
  nvr /usr/local/bin/nvr-fingerprint "${args[@]}"
fi

host=${NVR_PUBLIC_HOST:-}
if [ -z "$host" ]; then
  # The address clients use; inside a container the server cannot see it.
  host=$(curl -fsS --max-time 8 https://ipinfo.io/ip 2>/dev/null || true)
  [ -n "$host" ] || echo "nvr-entrypoint: could not find the public address; set NVR_PUBLIC_HOST" >&2
fi

server_args=(--browser /opt/nvr/browser/camoufox-bin --fingerprint "$FP" --state "$STATE" --listen "0.0.0.0:${NVR_PORT:-7878}")
[ -n "$host" ] && server_args+=(--public-host "$host")
[ -n "${NVR_PUBLIC_PORT:-}" ] && server_args+=(--public-port "$NVR_PUBLIC_PORT")
[ "${NVR_AUDIO:-1}" = 1 ] || server_args+=(--no-audio)
# shellcheck disable=SC2206
[ -n "${NVR_ARGS:-}" ] && server_args+=($NVR_ARGS)
[ -n "${NVR_START_URL:-}" ] && server_args+=("$NVR_START_URL")
if [ "$(id -u)" = 0 ]; then
  exec setpriv --reuid=nvr --regid=nvr --init-groups /opt/nvr/nvr-server "${server_args[@]}" "$@"
fi
exec /opt/nvr/nvr-server "${server_args[@]}" "$@"
