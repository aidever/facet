#!/bin/bash
# Cross-builds facet-client.exe for Windows x64 with MinGW-w64 (posix threads),
# statically linked so it needs no MinGW DLLs.
#   apt install mingw-w64 cmake; rustup target add x86_64-pc-windows-gnu
set -euo pipefail
cd "$(dirname "$0")/.."
GCC_LIB=$(dirname "$(x86_64-w64-mingw32-g++ -print-file-name=libstdc++.a)")
export CXXSTDLIB_x86_64_pc_windows_gnu=static=stdc++
export CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc
export CXX_x86_64_pc_windows_gnu=x86_64-w64-mingw32-g++
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-C target-feature=+crt-static -L $GCC_LIB -C link-arg=-static -C link-arg=-Wl,--stack,16777216"
# libopus is built from source by audiopus_sys; tell its CMake build it is cross-compiling.
export CMAKE_TOOLCHAIN_FILE_x86_64_pc_windows_gnu=$PWD/scripts/mingw-toolchain.cmake
cargo build --release --target x86_64-pc-windows-gnu -p facet-client "$@"
exe=target/x86_64-pc-windows-gnu/release/facet-client.exe
if x86_64-w64-mingw32-objdump -p "$exe" | grep -qiE 'DLL Name: lib(stdc|gcc|winpthread|opus)'; then
  echo "error: $exe depends on a MinGW runtime DLL" >&2
  exit 1
fi
ls -la "$exe"
