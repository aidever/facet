#!/bin/bash
# Renders the recorded browser session in tests/ with facet-replay and checks
# that the result shows the page (not a blank or garbage frame).
#   scripts/replay-test.sh <path to facet-replay>
set -euo pipefail
cd "$(dirname "$0")/.."
replay=$1
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
"$replay" tests/session.bin.zst "$out/frames" --every 1000000 > "$out/log.txt" 2>&1 || { cat "$out/log.txt"; exit 1; }
last="$out/frames/last.png"
python3 scripts/check-frame.py "$last" tests/session.expect.json
