#!/bin/bash
# Appends (or replaces) the NVR remote-input block in camoufox.cfg.
#   install-cfg.sh <dir containing camoufox.cfg> [nvr-input.cfg.js]
set -euo pipefail
dir=$1
js=${2:-$(dirname "$0")/nvr-input.cfg.js}
python3 - "$dir/camoufox.cfg" "$js" <<'PY'
import sys
cfg, add = sys.argv[1], sys.argv[2]
s = open(cfg).read()
mark = "\n// =================================================================\n// NVR REMOTE INPUT"
if mark in s:
    s = s[:s.index(mark)] + "\n"
open(cfg, "w").write(s + open(add).read())
PY
echo "installed NVR input block into $dir/camoufox.cfg"
