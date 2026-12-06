#!/bin/sh
# Saves the installer window layout to assets/dmg/DS_Store, which scripts/make-dmg.sh puts in
# every disk image. Run only after changing the layout below or the background size.
# Usage: scripts/make-dmg-layout.sh <path/to/LocalKVM.app>
# Lays the window out through Finder: the first run may ask to allow automation of Finder.
#
# Finder saves the settings set below into the volume's .DS_Store a moment later, but saves
# its defaults over them when the window closes (and again on any later change on the volume).
# So the layout is copied out while the window is still open, then the image is thrown away.
set -e
cd "$(dirname "$0")/.."
APP=$1
[ -d "$APP" ] || { echo "usage: $0 <path/to/LocalKVM.app>" >&2; exit 1; }

VOLNAME="Local KVM"
# Window content size matches the background (660x400); icon spots match make-dmg-background.swift.
WIN_W=660
WIN_H=400
ICON_SIZE=128
APP_X=180
APPS_X=480
ICON_Y=200
# Title bar plus the tab bar recent Finder keeps even with the toolbar hidden; the background
# starts below them. Where Finder shows no tab bar the window just has spare room at the bottom.
CHROME_H=68

if [ -e "/Volumes/$VOLNAME" ]; then
    echo "\"/Volumes/$VOLNAME\" is already mounted: eject it first" >&2
    exit 1
fi

WORK=$(mktemp -d)
cleanup() {
    [ -n "$DEV" ] && hdiutil detach "$DEV" -quiet -force 2>/dev/null || true
    rm -rf "$WORK"
}
trap cleanup EXIT

mkdir "$WORK/src" "$WORK/src/.background"
ditto "$APP" "$WORK/src/LocalKVM.app"
ln -s /Applications "$WORK/src/Applications"
tiffutil -cathidpicheck assets/dmg/background.png assets/dmg/background@2x.png \
    -out "$WORK/src/.background/background.tiff" >/dev/null 2>&1

hdiutil create -quiet -volname "$VOLNAME" -srcfolder "$WORK/src" -fs HFS+ -format UDRW \
    -size "$(( $(du -sm "$WORK/src" | cut -f1) + 20 ))m" "$WORK/rw.dmg"
# The whole-disk device of the volume mounted at exactly /Volumes/$VOLNAME.
DEV=$(hdiutil attach -readwrite -noverify -noautoopen "$WORK/rw.dmg" 2>/dev/null |
    awk -v mp="/Volumes/$VOLNAME" -F '\t' '$NF == mp { sub(/s[0-9]+[[:space:]]*$/, "", $1); print $1 }')
[ -n "$DEV" ] || { echo "could not mount the writable image at /Volumes/$VOLNAME" >&2; exit 1; }

osascript <<OSA
tell application "Finder"
    tell disk "$VOLNAME"
        open
        delay 2 -- the window must exist before its view options can be set
        set w to container window
        set current view of w to icon view
        set toolbar visible of w to false
        set statusbar visible of w to false
        set pathbar visible of w to false
        set the bounds of w to {200, 120, 200 + $WIN_W, 120 + $WIN_H + $CHROME_H}
        set opts to the icon view options of w
        set arrangement of opts to not arranged
        set icon size of opts to $ICON_SIZE
        set text size of opts to 13
        set background picture of opts to file ".background:background.tiff"
        set position of item "LocalKVM.app" of w to {$APP_X, $ICON_Y}
        set position of item "Applications" of w to {$APPS_X, $ICON_Y}
        update without registering applications
    end tell
end tell
OSA

# The saved layout is complete once it names the background picture.
DS="/Volumes/$VOLNAME/.DS_Store"
for _ in $(seq 1 20); do
    [ -f "$DS" ] && grep -aq "background.tiff" "$DS" && break
    sleep 1
done
grep -aq "background.tiff" "$DS" 2>/dev/null || { echo "Finder did not save the layout" >&2; exit 1; }
sleep 2 # let the write finish
cp "$DS" assets/dmg/DS_Store
osascript -e "tell application \"Finder\" to close container window of disk \"$VOLNAME\"" || true
echo "Saved assets/dmg/DS_Store"
