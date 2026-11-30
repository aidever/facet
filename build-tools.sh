#!/bin/bash
# Build nvr-server (Linux) and nvr-client (Linux + Windows) release binaries.
# Run on the build host after the Gecko tree has nvr-client/ and nvr-server/
# in gfx/wr (see README.md). Output goes to $OUT (default /build/nvr-dist).
#
# Needs: rustup target x86_64-pc-windows-gnu, gcc-mingw-w64-x86-64 and
# g++-mingw-w64-x86-64 (posix threads variant).
set -euo pipefail
SRC=${SRC:-/build/camoufox/browser/camoufox-159.0-beta.35}
OUT=${OUT:-/build/nvr-dist}
TARGET_DIR=${TARGET_DIR:-/build/nvr-target-dist}
source ~/.cargo/env 2>/dev/null || true

REL=(--release --config profile.release.debug=false --config profile.release.strip=true)
cd "$SRC/gfx/wr"

echo "== linux: nvr-server, nvr-client, nvr-replay"
CARGO_TARGET_DIR=$TARGET_DIR cargo build "${REL[@]}" -p nvr-server -p nvr-client

echo "== windows: nvr-client.exe, nvr-replay.exe (static, no MinGW DLLs)"
GCC_LIB=$(dirname "$(x86_64-w64-mingw32-g++ -print-file-name=libstdc++.a)")
CXXSTDLIB_x86_64_pc_windows_gnu=static=stdc++ \
CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc \
CXX_x86_64_pc_windows_gnu=x86_64-w64-mingw32-g++ \
CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-C target-feature=+crt-static -L $GCC_LIB -C link-arg=-static -C link-arg=-Wl,--stack,16777216" \
CARGO_TARGET_DIR=$TARGET_DIR cargo build "${REL[@]}" --target x86_64-pc-windows-gnu -p nvr-client

mkdir -p "$OUT/linux" "$OUT/windows"
cp "$TARGET_DIR"/release/{nvr-server,nvr-client,nvr-replay} "$OUT/linux/"
cp "$TARGET_DIR"/x86_64-pc-windows-gnu/release/{nvr-client,nvr-replay}.exe "$OUT/windows/"

if x86_64-w64-mingw32-objdump -p "$OUT/windows/nvr-client.exe" | grep -qiE 'DLL Name: lib(stdc|gcc|winpthread)'; then
  echo "error: nvr-client.exe still depends on a MinGW runtime DLL" >&2
  exit 1
fi
ls -la "$OUT"/linux "$OUT"/windows
