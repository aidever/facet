#!/usr/bin/env bash
# Attaches one platform's release artifacts to a GitHub Release independently,
# incrementally merging latest.json and SHA256SUMS so Linux, Windows, and macOS
# never block or overwrite each other.
#
# Usage: scripts/release-attach.sh <tag> <version> <dist_dir>
set -euo pipefail

TAG="$1"
VERSION="$2"
DIST="$3"
REPO="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY required}"

# Pick release notes matching v<version> or <tag>.
NOTES_FILE=$(mktemp)
trap 'rm -f "$NOTES_FILE"' EXIT
if [ -f "docs/release-notes/${TAG}.md" ]; then
  cp "docs/release-notes/${TAG}.md" "$NOTES_FILE"
elif [ -f "docs/release-notes/v${VERSION}.md" ]; then
  cp "docs/release-notes/v${VERSION}.md" "$NOTES_FILE"
else
  echo "Facet ${TAG}" > "$NOTES_FILE"
fi

# Create draft release if it does not exist yet (safe under concurrent jobs).
if ! gh release view "$TAG" -R "$REPO" >/dev/null 2>&1; then
  gh release create "$TAG" -R "$REPO" --draft --title "$TAG" --notes-file "$NOTES_FILE" || true
fi

# Upload this platform's artifacts first.
shopt -s nullglob
FILES=("$DIST"/*)
if [ ${#FILES[@]} -eq 0 ]; then
  echo "No files in $DIST" >&2
  exit 1
fi
gh release upload "$TAG" -R "$REPO" --clobber "${FILES[@]}"

# Incrementally merge latest.json (with retry in case another platform uploads simultaneously).
TMP=$(mktemp -d)
trap 'rm -rf "$TMP" "$NOTES_FILE"' EXIT

for attempt in 1 2 3; do
  rm -f "$TMP/prev-latest.json" "$DIST/latest.json"
  gh release download "$TAG" -R "$REPO" -p "latest.json" -O "$TMP/prev-latest.json" >/dev/null 2>&1 || true
  python3 scripts/updater-manifest.py "$DIST" "$VERSION" "$REPO" "$NOTES_FILE" --tag "$TAG" --merge "$TMP/prev-latest.json"
  if [ -f "$DIST/latest.json" ]; then
    if gh release upload "$TAG" -R "$REPO" --clobber "$DIST/latest.json"; then
      break
    fi
  else
    break
  fi
  sleep $((attempt * 2))
done

# Incrementally merge SHA256SUMS.
for attempt in 1 2 3; do
  rm -f "$TMP/prev-sums" "$TMP/new-sums" "$TMP/merged-sums"
  gh release download "$TAG" -R "$REPO" -p "SHA256SUMS" -O "$TMP/prev-sums" >/dev/null 2>&1 || true
  (cd "$DIST" && sha256sum -- * | grep -v ' SHA256SUMS$' > "$TMP/new-sums")
  python3 - "$TMP/prev-sums" "$TMP/new-sums" "$TMP/merged-sums" <<'PY'
import os, sys
sums = {}
for path in (sys.argv[1], sys.argv[2]):
    if not os.path.exists(path):
        continue
    for line in open(path, encoding="utf-8"):
        line = line.strip()
        if not line:
            continue
        parts = line.split(None, 1)
        if len(parts) == 2:
            sums[parts[1].lstrip("*")] = parts[0]
with open(sys.argv[3], "w", encoding="utf-8") as f:
    for name in sorted(sums):
        f.write(f"{sums[name]}  {name}\n")
PY
  if gh release upload "$TAG" -R "$REPO" --clobber "$TMP/merged-sums#SHA256SUMS"; then
    break
  fi
  sleep $((attempt * 2))
done
