#!/bin/bash
# Run as the unprivileged test user. Requires systemd and a disposable host.
# The helper never allocates pressure outside its named bounded cgroup.
set -euo pipefail
[[ $(id -u) -ne 0 ]]
: "${FACET_SERVER:?}" "${FACET_BROWSER:?}"
exec env FACET_TEST_IDLE_SEC=2 FACET_TEST_PRESSURE=1 python3 -B tests/workspaces/runtime.py "$FACET_SERVER" "$FACET_BROWSER"
