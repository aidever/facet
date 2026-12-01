#!/bin/bash
# Container start: makes the fingerprint on first start, then runs
# facet-server as the user facet. Other commands (facet-server link,
# facet-fingerprint ..., bash) run as given.
set -euo pipefail
STATE=/var/lib/facet
FP=$STATE/fingerprint.json

# Runs as the user facet (when started as root).
facet() {
  if [ "$(id -u)" = 0 ]; then setpriv --reuid=facet --regid=facet --init-groups "$@"; else "$@"; fi
}

if [ "$(id -u)" = 0 ]; then
  mkdir -p "$STATE"
  # A volume from an older container or the host may be owned by root.
  [ "$(stat -c %U "$STATE")" = facet ] || chown -R facet:facet "$STATE"
  chmod 700 "$STATE"
fi

case "${1:-}" in
  link) exec /opt/facet/facet-server link --state "$STATE" ;;
  ""|-*) ;;
  *) exec "$@" ;;
esac

if [ ! -s "$FP" ] || [ "${FACET_REGENERATE:-0}" = 1 ]; then
  args=(--os "${FACET_OS:-windows}" --out "$FP")
  [ -n "${FACET_PROXY:-}" ] && args+=("--proxy=$FACET_PROXY")
  [ "${FACET_GEOIP:-1}" = 1 ] && args+=(--geoip)
  [ -n "${FACET_LOCALE:-}" ] && args+=("--locale=$FACET_LOCALE")
  echo "facet-entrypoint: making a browser identity (${FACET_OS:-windows}${FACET_PROXY:+, proxy $FACET_PROXY})"
  facet /usr/local/bin/facet-fingerprint "${args[@]}"
fi

host=${FACET_PUBLIC_HOST:-}
if [ -z "$host" ]; then
  # The address clients use; inside a container the server cannot see it.
  host=$(curl -fsS --max-time 8 https://ipinfo.io/ip 2>/dev/null || true)
  [ -n "$host" ] || echo "facet-entrypoint: could not find the public address; set FACET_PUBLIC_HOST" >&2
fi

server_args=(--browser /opt/facet/browser/camoufox-bin --fingerprint "$FP" --state "$STATE" --listen "0.0.0.0:${FACET_PORT:-7878}")
[ -n "$host" ] && server_args+=(--public-host "$host")
[ -n "${FACET_PUBLIC_PORT:-}" ] && server_args+=(--public-port "$FACET_PUBLIC_PORT")
[ "${FACET_AUDIO:-1}" = 1 ] || server_args+=(--no-audio)
# shellcheck disable=SC2206
[ -n "${FACET_ARGS:-}" ] && server_args+=($FACET_ARGS)
[ -n "${FACET_START_URL:-}" ] && server_args+=("$FACET_START_URL")
if [ "$(id -u)" = 0 ]; then
  exec setpriv --reuid=facet --regid=facet --init-groups /opt/facet/facet-server "${server_args[@]}" "$@"
fi
exec /opt/facet/facet-server "${server_args[@]}" "$@"
