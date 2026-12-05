#!/bin/sh
# Cross-builds dist/windows/local-kvm.exe on macOS.
# Needs: brew install mingw-w64 && rustup target add x86_64-pc-windows-gnu
set -e
cd "$(dirname "$0")/.."
TARGET=x86_64-pc-windows-gnu
CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc cargo build --release --target "$TARGET"
mkdir -p dist/windows
cp "target/$TARGET/release/local-kvm.exe" config.example.toml dist/windows/
echo "Built dist/windows/local-kvm.exe"
