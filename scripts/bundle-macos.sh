#!/bin/sh
# Builds dist/LocalKVM.app (ad-hoc signed). Run on macOS.
set -e
cd "$(dirname "$0")/.."
cargo build --release
APP=dist/LocalKVM.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp target/release/local-kvm "$APP/Contents/MacOS/local-kvm"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"\>
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>LocalKVM</string>
  <key>CFBundleDisplayName</key><string>Local KVM</string>
  <key>CFBundleIdentifier</key><string>dev.local.kvm</string>
  <key>CFBundleExecutable</key><string>local-kvm</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
codesign --force --deep --sign - "$APP"
echo "Built $APP"
