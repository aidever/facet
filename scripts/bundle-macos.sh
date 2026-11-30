#!/bin/bash
# Makes "NVR Browser.app" (universal: Apple silicon + Intel) from the two
# nvr-client builds, signs it ad hoc and zips it.
#   scripts/bundle-macos.sh <arm64 nvr-client> <x86_64 nvr-client> <out-dir>
set -euo pipefail
arm=$1 x86=$2 out=$3
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$(dirname "$0")/../Cargo.toml" | head -1)
app="$out/NVR Browser.app"
rm -rf "$app" && mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
lipo -create -output "$app/Contents/MacOS/nvr-client" "$arm" "$x86"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>NVR Browser</string>
  <key>CFBundleDisplayName</key><string>NVR Browser</string>
  <key>CFBundleIdentifier</key><string>io.github.aidever.nvr-browser</string>
  <key>CFBundleExecutable</key><string>nvr-client</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSApplicationCategoryType</key><string>public.app-category.productivity</string>
</dict>
</plist>
PLIST
codesign --force --deep -s - "$app"
(cd "$out" && ditto -c -k --keepParent "NVR Browser.app" nvr-client-macos-universal.zip)
rm -rf "$app"
ls -la "$out"
