#!/bin/sh
# Builds dist/LocalKVM.app as a universal (arm64 + x86_64) binary. Run on macOS.
#
# Environment:
#   BUNDLE_ID       bundle identifier (default kr.bainble.lkvm). Never change it after a
#                   release: macOS ties the Accessibility/Input Monitoring grants to it.
#   SIGN_IDENTITY   e.g. "Developer ID Application: Name (TEAMID)". Unset: ad-hoc signing,
#                   for local use only.
#   NOTARY_PROFILE  notarytool keychain profile (xcrun notarytool store-credentials). With
#                   SIGN_IDENTITY: the app and the DMG are notarized and stapled.
#   NOTARY_KEY, NOTARY_KEY_ID, NOTARY_ISSUER
#                   instead of NOTARY_PROFILE: an App Store Connect API key (.p8 path, key
#                   ID, issuer ID), as the release workflow uses. Takes precedence when set.
# Output: dist/LocalKVM.app and dist/LocalKVM-<version>.dmg
set -e
cd "$(dirname "$0")/.."

# Signing values kept out of the repository (see docs/RELEASE.md); the environment still wins.
# shellcheck disable=SC1091
[ -f scripts/release.local.env ] && . ./scripts/release.local.env

BUNDLE_ID=${BUNDLE_ID:-kr.bainble.lkvm}
SIGN_IDENTITY=${SIGN_IDENTITY:-}
NOTARY_PROFILE=${NOTARY_PROFILE:-}
NOTARY_KEY=${NOTARY_KEY:-}
if [ -n "$NOTARY_KEY" ]; then
    [ -n "${NOTARY_KEY_ID:-}" ] && [ -n "${NOTARY_ISSUER:-}" ] ||
        { echo "NOTARY_KEY needs NOTARY_KEY_ID and NOTARY_ISSUER" >&2; exit 1; }
    NOTARY_AUTH="API key $NOTARY_KEY_ID"
else
    NOTARY_AUTH=$NOTARY_PROFILE
fi
TARGETS="aarch64-apple-darwin x86_64-apple-darwin"
APP=dist/LocalKVM.app
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
[ -n "$VERSION" ] || { echo "cannot read version from Cargo.toml" >&2; exit 1; }

installed=$(rustup target list --installed)
for t in $TARGETS; do
    case "$installed" in
        *"$t"*) ;;
        *) echo "missing Rust target $t; run: rustup target add $t" >&2; exit 1 ;;
    esac
done

bins=""
for t in $TARGETS; do
    cargo build --release --target "$t"
    bins="$bins target/$t/release/local-kvm"
done

DMG=dist/LocalKVM-$VERSION.dmg
# A failed run must not leave an older or unnotarized DMG under the release name.
rm -rf "$APP" "$DMG"
mkdir -p "$APP/Contents/MacOS"
# shellcheck disable=SC2086 # $bins is a space-separated list of paths without spaces
lipo -create $bins -output "$APP/Contents/MacOS/local-kvm"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>LocalKVM</string>
  <key>CFBundleDisplayName</key><string>Local KVM</string>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleExecutable</key><string>local-kvm</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSUIElement</key><true/>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>NSLocalNetworkUsageDescription</key><string>Local KVM needs local network access to find your other computer and share the mouse and keyboard with it.</string>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleLocalizations</key><array><string>en</string><string>ko</string></array>
  <key>NSBonjourServices</key><array><string>_lkvm._tcp</string></array>
</dict></plist>
PLIST

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

# App icon: AppIcon.icns built from the 1024 px master.
ICONSET="$TMP/AppIcon.iconset"
mkdir "$ICONSET"
for s in 16 32 128 256 512; do
    sips -z "$s" "$s" assets/icons/app-1024.png --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
    sips -z "$((s * 2))" "$((s * 2))" assets/icons/app-1024.png --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done
mkdir -p "$APP/Contents/Resources"
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"

# Permission prompt text: English in Info.plist, Korean for Korean systems.
mkdir -p "$APP/Contents/Resources/ko.lproj"
cat > "$APP/Contents/Resources/ko.lproj/InfoPlist.strings" <<'STRINGS'
"NSLocalNetworkUsageDescription" = "다른 컴퓨터를 찾고 마우스·키보드를 공유하려면 로컬 네트워크 접근이 필요합니다.";
STRINGS

# Runs notarytool with the API key or the keychain profile.
notary() {
    if [ -n "$NOTARY_KEY" ]; then
        xcrun notarytool "$@" --key "$NOTARY_KEY" --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER"
    else
        xcrun notarytool "$@" --keychain-profile "$NOTARY_PROFILE"
    fi
}

# Submits $1 for notarization and waits; on rejection prints Apple's log and stops.
notarize() {
    out=$(notary submit "$1" --wait --output-format json) || true
    id=$(printf '%s' "$out" | plutil -extract id raw -o - - 2>/dev/null || true)
    status=$(printf '%s' "$out" | plutil -extract status raw -o - - 2>/dev/null || true)
    if [ "$status" != "Accepted" ]; then
        echo "notarization of $1 failed (status: ${status:-none})" >&2
        printf '%s\n' "$out" >&2
        [ -n "$id" ] && notary log "$id" >&2
        exit 1
    fi
}

if [ -n "$SIGN_IDENTITY" ]; then
    codesign --force --options runtime --timestamp --sign "$SIGN_IDENTITY" "$APP"
else
    codesign --force --sign - "$APP"
fi
if [ -n "$SIGN_IDENTITY" ] && [ -n "$NOTARY_AUTH" ]; then
    ditto -c -k --keepParent "$APP" "$TMP/app.zip"
    notarize "$TMP/app.zip"
    xcrun stapler staple "$APP"
fi

# Disk image: the app and a link to /Applications to drag it onto, on the styled background.
# Built, signed and notarized in the temp dir; moved to $DMG only once every step passed.
img="$TMP/LocalKVM.dmg"
./scripts/make-dmg.sh "$APP" "$img" >/dev/null
if [ -n "$SIGN_IDENTITY" ]; then
    codesign --force --timestamp --sign "$SIGN_IDENTITY" "$img"
fi
if [ -n "$SIGN_IDENTITY" ] && [ -n "$NOTARY_AUTH" ]; then
    notarize "$img"
    xcrun stapler staple "$img"
fi
mv "$img" "$DMG"

echo "Built $APP and $DMG ($VERSION, $BUNDLE_ID)"
if [ -n "$SIGN_IDENTITY" ] && [ -n "$NOTARY_AUTH" ]; then
    echo "notarized: ready to distribute"
elif [ -n "$SIGN_IDENTITY" ]; then
    echo "WARNING: signed, NOT notarized: not ready to distribute (set NOTARY_PROFILE or NOTARY_KEY)"
else
    [ -n "$NOTARY_AUTH" ] && echo "notarization credentials ignored: notarization needs SIGN_IDENTITY"
    echo "ad-hoc: local use only"
fi
