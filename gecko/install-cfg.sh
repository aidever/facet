#!/bin/bash
# Appends (or replaces) the NVR remote-input block in camoufox.cfg.
#   install-cfg.sh <dir containing camoufox.cfg> [nvr-input.cfg.js]
set -euo pipefail
dir=$1
js=${2:-$(dirname "$0")/nvr-input.cfg.js}
python3 - "$dir/camoufox.cfg" "$js" "$(dirname "$0")/workspaces.js" <<'PY'
import sys
cfg, add = sys.argv[1], sys.argv[2]
s = open(cfg).read()
mark = "\n// =================================================================\n// NVR REMOTE INPUT"
if mark in s:
    s = s[:s.index(mark)] + "\n"
from pathlib import Path
workspace = Path(sys.argv[3])
code = workspace.read_text()
for module in ("power",):
    marker = "// FACET_WORKSPACE_" + module.upper()
    if code.count(marker) != 1:
        raise SystemExit(f"Missing workspace component {module}")
    code = code.replace(marker, workspace.with_name(f"workspace-{module}.js").read_text())
block = open(add).read().replace("// FACET_WORKSPACE_IMPLEMENTATION", code)
open(cfg, "w").write(s + block)
PY
echo "installed NVR input block into $dir/camoufox.cfg"
