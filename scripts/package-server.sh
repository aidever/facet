#!/bin/bash
# Builds the server release tarball:
#   facet-server-VERSION/{facet-server, facet-relay, facet-fingerprint, install.sh, browser/, camoufox-python/, README.md, LICENSE}
#
#   scripts/package-server.sh <browser package .zip or dir> <camoufox repo>/python [out-dir]
#
# The browser package is the Camoufox build with gecko/nvr-gecko.patch,
# packaged with fonts and fontconfigs (Camoufox's scripts/package.py, see
# README). facet-server is built here.
set -euo pipefail
cd "$(dirname "$0")/.."
browser=$1 pylib=$2 out=${3:-dist}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
name=facet-server-$version
stage=$out/$name
rm -rf "$stage" && mkdir -p "$stage"

cargo build --release -p facet-server -p facet-relay
install -m 755 target/release/facet-server target/release/facet-relay "$stage/"
install -m 755 server/install.sh server/facet-fingerprint "$stage/"
cp README.md LICENSE "$stage/"

if [ -d "$browser" ]; then
  cp -a "$browser" "$stage/browser"
else
  mkdir -p "$stage/browser"
  unzip -q "$browser" -d "$stage/browser"
fi
# A package with a top-level camoufox/ directory: flatten it.
if [ ! -e "$stage/browser/camoufox-bin" ] && [ -e "$stage/browser/camoufox/camoufox-bin" ]; then
  mv "$stage/browser/camoufox" "$stage/browser.tmp" && rm -rf "$stage/browser" && mv "$stage/browser.tmp" "$stage/browser"
fi
[ -x "$stage/browser/camoufox-bin" ] || { echo "no camoufox-bin in $browser" >&2; exit 1; }
[ -d "$stage/browser/fontconfig" ] || { echo "the browser package has no fontconfig/ (package it with Camoufox's package.py)" >&2; exit 1; }
gecko/install-cfg.sh "$stage/browser" gecko/nvr-input.cfg.js
# The name the browser's own pages and dialogs show, and (for Facet itself)
# the logo and wordmark of the new tab page.
brand=${FACET_BRAND:-Facet}
images=()
[ "$brand" = Facet ] && images=(--images gecko/branding)
python3 scripts/rebrand.py "$stage/browser" --name "$brand" "${images[@]}"

mkdir -p "$stage/camoufox-python"
(cd "$pylib" && tar cf - --exclude=tests --exclude=__pycache__ --exclude='*.egg-info' --exclude=.pytest_cache .) | tar xf - -C "$stage/camoufox-python"

tar czf "$out/$name-linux-x86_64.tar.gz" -C "$out" "$name"
ls -la "$out/$name-linux-x86_64.tar.gz"
