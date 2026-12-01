#!/bin/bash
# Makes "Facet.app" (universal: Apple silicon + Intel) from the two
# facet-client builds, signs it (with $MACOS_SIGN_IDENTITY, see
# scripts/macos-import-cert.sh; ad hoc without it) and zips it.
#   scripts/bundle-macos.sh <arm64 facet-client> <x86_64 facet-client> <out-dir>
set -euo pipefail
arm=$1 x86=$2 out=$3
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$(dirname "$0")/../Cargo.toml" | head -1)
app="$out/Facet.app"
rm -rf "$app" && mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
lipo -create -output "$app/Contents/MacOS/facet-client" "$arm" "$x86"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Facet</string>
  <key>CFBundleDisplayName</key><string>Facet</string>
  <key>CFBundleIdentifier</key><string>io.github.aidever.facet</string>
  <key>CFBundleExecutable</key><string>facet-client</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSApplicationCategoryType</key><string>public.app-category.productivity</string>
</dict>
</plist>
PLIST
# The same certificate and identifier every version: macOS keeps the
# permissions granted to the previous version.
codesign --force --sign "${MACOS_SIGN_IDENTITY:--}" --identifier io.github.aidever.facet --timestamp=none "$app"
codesign -dvv "$app" 2>&1 | grep -E '^(Identifier|Authority|Signature)=' || true
(cd "$out" && ditto -c -k --keepParent "Facet.app" facet-client-macos-universal.zip)
rm -rf "$app"
ls -la "$out"
