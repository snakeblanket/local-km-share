#!/bin/sh
# Builds the styled installer disk image: the app and an Applications link on the background
# from assets/dmg, laid out by the saved Finder layout assets/dmg/DS_Store. No Finder needed.
# Usage: scripts/make-dmg.sh <path/to/LocalKVM.app> <out.dmg>
#
# The layout refers to "/.background/background.tiff" on a volume named "Local KVM" and to
# items named LocalKVM.app and Applications: keep those names. To change the layout, edit
# scripts/make-dmg-layout.sh (and the background, scripts/make-dmg-background.swift), then
# run it to save a new assets/dmg/DS_Store.
set -e
cd "$(dirname "$0")/.."
APP=$1
OUT=$2
[ -d "$APP" ] && [ -n "$OUT" ] || { echo "usage: $0 <app> <out.dmg>" >&2; exit 1; }
[ "$(basename "$APP")" = LocalKVM.app ] || { echo "the app must be named LocalKVM.app (the layout names it)" >&2; exit 1; }

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

mkdir "$WORK/src" "$WORK/src/.background"
ditto "$APP" "$WORK/src/LocalKVM.app"
ln -s /Applications "$WORK/src/Applications"
tiffutil -cathidpicheck assets/dmg/background.png assets/dmg/background@2x.png \
    -out "$WORK/src/.background/background.tiff" >/dev/null 2>&1
cp assets/dmg/DS_Store "$WORK/src/.DS_Store"

rm -f "$OUT"
hdiutil create -quiet -volname "Local KVM" -srcfolder "$WORK/src" -fs HFS+ \
    -format UDZO -imagekey zlib-level=9 "$OUT"
echo "Built $OUT"
