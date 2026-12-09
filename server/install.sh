#!/bin/bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at http://mozilla.org/MPL/2.0/.
#
# Installs (or upgrades) the Facet server on a Linux x86-64 machine
# (Debian 12+ / Ubuntu 22.04+; other distributions need the packages below
# installed by hand):
#
#   sudo ./install.sh [--port 7878] [--os windows|macos|linux] [--proxy URL] [--no-geoip] [--start-url URL]
#   sudo ./install.sh --uninstall [--purge]
#
# Files: /opt/facet (program), /etc/facet (fingerprint, settings),
# /var/lib/facet (browser profile, TLS key, token, downloads). The service
# runs as the system user "facet".
set -euo pipefail

PREFIX=/opt/facet
ETC=/etc/facet
STATE=/var/lib/facet
SRC=$(cd "$(dirname "$0")" && pwd)

port=7878 os=windows proxy="" geoip=1 start_url="" uninstall=0 purge=0
while [ $# -gt 0 ]; do
  case $1 in
    --port) port=$2; shift ;;
    --os) os=$2; shift ;;
    --proxy) proxy=$2; shift ;;
    --no-geoip) geoip=0 ;;
    --start-url) start_url=$2; shift ;;
    --uninstall) uninstall=1 ;;
    --purge) purge=1 ;;
    -h|--help) sed -n '6,16p' "$0"; exit 0 ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done

say() { printf '\033[1m==> %s\033[0m\n' "$*"; }
[ "$(id -u)" = 0 ] || { echo "run as root (sudo $0)" >&2; exit 1; }

if [ $uninstall = 1 ]; then
  systemctl disable --now facet 2>/dev/null || true
  rm -f /etc/systemd/system/facet.service /usr/local/bin/facet-server /usr/local/bin/facet-fingerprint
  systemctl daemon-reload
  rm -rf "$PREFIX"
  if [ $purge = 1 ]; then
    rm -rf "$ETC" "$STATE"
    userdel facet 2>/dev/null || true
    say "removed Facet and all its data"
  else
    say "removed Facet (kept $ETC and $STATE; --purge removes them)"
  fi
  exit 0
fi

[ "$(uname -m)" = x86_64 ] || { echo "only x86-64 Linux is supported" >&2; exit 1; }

say "installing system packages"
if command -v apt-get >/dev/null; then
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  pkgs="pulseaudio pulseaudio-utils python3 python3-venv fontconfig libgtk-3-0 libdbus-glib-1-2 libxtst6 libx11-xcb1 libpci3 libegl1"
  # Ubuntu 24.04+ renamed libasound2.
  if apt-cache show libasound2t64 >/dev/null 2>&1; then pkgs="$pkgs libasound2t64"; else pkgs="$pkgs libasound2"; fi
  apt-get install -y -qq --no-install-recommends $pkgs >/dev/null
elif command -v dnf >/dev/null; then
  dnf install -y -q pulseaudio pulseaudio-utils python3 fontconfig gtk3 dbus-glib libXtst alsa-lib pciutils-libs mesa-libEGL
else
  echo "unknown distribution: install pulseaudio, pulseaudio-utils, python3 (venv), gtk3, dbus-glib, libXtst, alsa-lib yourself" >&2
fi

id facet >/dev/null 2>&1 || useradd --system --home-dir "$STATE" --shell /usr/sbin/nologin facet

say "installing to $PREFIX"
systemctl stop facet 2>/dev/null || true
mkdir -p "$PREFIX"
rm -rf "$PREFIX/browser.new"
cp -a "$SRC/browser" "$PREFIX/browser.new"
rm -rf "$PREFIX/browser" && mv "$PREFIX/browser.new" "$PREFIX/browser"
install -m 755 "$SRC/facet-server" "$PREFIX/facet-server"
install -m 755 "$SRC/facet-fingerprint" "$PREFIX/facet-fingerprint"
rm -rf "$PREFIX/camoufox-python" && cp -a "$SRC/camoufox-python" "$PREFIX/camoufox-python"
for f in README.md LICENSE; do [ -f "$SRC/$f" ] && cp "$SRC/$f" "$PREFIX/"; done

say "installing the fingerprint generator (Python venv)"
[ -x "$PREFIX/venv/bin/python" ] || python3 -m venv "$PREFIX/venv"
"$PREFIX/venv/bin/pip" install -q --upgrade pip
"$PREFIX/venv/bin/pip" install -q "$PREFIX/camoufox-python[geoip]"
cat > /usr/local/bin/facet-fingerprint <<EOF
#!/bin/sh
exec "$PREFIX/venv/bin/python" "$PREFIX/facet-fingerprint" --browser "$PREFIX/browser/camoufox-bin" "\$@"
EOF
chmod 755 /usr/local/bin/facet-fingerprint
# The fingerprint data model is downloaded and set up on first use, into the
# package directory, which the service account cannot write: do that now as
# root (also on upgrades, where the venv is new but fingerprint.json stays).
model=$("$PREFIX/venv/bin/python" -c 'import fpgen.pkgman as p; print(p.DATA_DIR)')
if [ ! -e "$model/.pinned-model" ]; then
  say "setting up the fingerprint data model"
  tmp=$(mktemp -d)
  HOME=/root /usr/local/bin/facet-fingerprint --os windows --out "$tmp/fp.json" >/dev/null
  rm -rf "$tmp"
fi
ln -sf "$PREFIX/facet-server" /usr/local/bin/facet-server

mkdir -p "$ETC" "$STATE"
# -R: an existing profile (e.g. from a manual install run as root) moves over.
chown -R facet:facet "$STATE"
chmod 700 "$STATE"
if [ ! -s "$ETC/fingerprint.json" ] || [ -n "$proxy" ]; then
  geo=""; [ $geoip = 1 ] && geo=", location from IP"
  say "generating a browser identity ($os${proxy:+, proxy $proxy}$geo)"
  args=(--os "$os" --out "$ETC/fingerprint.json")
  [ -n "$proxy" ] && args+=(--proxy "$proxy")
  [ $geoip = 1 ] && args+=(--geoip)
  # The fingerprint data model and GeoIP database are downloaded on first use.
  HOME=/root /usr/local/bin/facet-fingerprint "${args[@]}"
  chown root:facet "$ETC/fingerprint.json"
  chmod 640 "$ETC/fingerprint.json"
else
  say "keeping the identity in $ETC/fingerprint.json (facet-fingerprint makes a new one)"
fi
if [ ! -f "$ETC/facet.env" ]; then
  cat > "$ETC/facet.env" <<EOF
# Extra facet-server options (see facet-server --help), e.g.
#   FACET_ARGS=--max-log-mb 1024 --public-host my.domain.example
FACET_ARGS=
# Page opened when the browser has no saved session.
FACET_START_URL=${start_url:-https://www.google.com}
FACET_LISTEN=0.0.0.0:$port
EOF
fi
# Settings files from older versions lack some variables.
grep -q '^FACET_LISTEN=' "$ETC/facet.env" || echo "FACET_LISTEN=0.0.0.0:$port" >> "$ETC/facet.env"
grep -q '^FACET_ARGS=' "$ETC/facet.env" || echo "FACET_ARGS=" >> "$ETC/facet.env"
grep -q '^FACET_START_URL=' "$ETC/facet.env" || echo "FACET_START_URL=${start_url:-https://www.google.com}" >> "$ETC/facet.env"
chmod 640 "$ETC/facet.env"; chown root:facet "$ETC/facet.env"

cat > /etc/systemd/system/facet.service <<EOF
[Unit]
Description=Facet server (cloud browser streamed to Facet clients)
After=network-online.target
Wants=network-online.target

[Service]
User=facet
Group=facet
EnvironmentFile=$ETC/facet.env
Environment=MOZ_CRASHREPORTER_DISABLE=1
ExecStart=$PREFIX/facet-server --browser $PREFIX/browser/camoufox-bin --fingerprint $ETC/fingerprint.json --state $STATE --listen \${FACET_LISTEN} \$FACET_ARGS \$FACET_START_URL
Restart=always
RestartSec=3
KillMode=mixed
TimeoutStopSec=20
NoNewPrivileges=yes
ProtectSystem=full
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths=$STATE

[Install]
WantedBy=multi-user.target
EOF
systemctl daemon-reload
systemctl enable facet >/dev/null 2>&1
# An upgrade restarts the running server with the new version (the browsers
# save their sessions and start again); link.txt shows when it is back.
rm -f "$STATE/link.txt"
systemctl restart facet

if command -v ufw >/dev/null && ufw status 2>/dev/null | grep -q "Status: active"; then
  ufw allow "${port}/tcp" >/dev/null && say "opened port $port/tcp in ufw"
  # Input events as QUIC datagrams (optional: clients fall back to TCP).
  ufw allow "${port}/udp" >/dev/null && say "opened port $port/udp in ufw"
fi

say "waiting for the server"
for _ in $(seq 1 30); do
  [ -s "$STATE/link.txt" ] && break
  sleep 1
done
if [ -s "$STATE/link.txt" ]; then
  echo
  echo "Facet is running. Client link (keep it secret: it grants control of the browser):"
  echo
  echo "    $(cat "$STATE/link.txt")"
  echo
  echo "Copy it, then start Facet on your computer (it picks the link up from the clipboard)."
  echo "Show it again with: sudo facet-server link"
  echo "Logs: journalctl -u facet -f"
else
  echo "the server did not start; see: journalctl -u facet -e" >&2
  exit 1
fi
