#!/bin/sh
# Cross-builds dist/windows/local-kvm.exe on macOS.
# Needs: brew install mingw-w64 && rustup target add x86_64-pc-windows-gnu
set -e
cd "$(dirname "$0")/.."
TARGET=x86_64-pc-windows-gnu
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
# embed-resource compiles assets/windows/app.rc (the exe icon) with this windres
export RC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-windres
cargo build --release --target "$TARGET"
mkdir -p dist/windows
cp "target/$TARGET/release/local-kvm.exe" dist/windows/
echo "Built dist/windows/local-kvm.exe"
