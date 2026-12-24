#!/bin/sh
# Builds the live words helper into <dir>/Bolo Live Words.app (macOS).
#
# macOS ties the Speech Recognition permission to the exact signed contents, so the same
# sources must give the same bytes wherever they are built: fixed names, no paths, no dates.
set -eu
[ $# -eq 1 ] || { echo "usage: build-live.sh <dir>" >&2; exit 2; }
repo="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$1"
work="$(mktemp -d "${TMPDIR:-/tmp}/bolo-live.XXXXXX")"
trap 'rm -rf "$work"' EXIT
app="$work/Bolo Live Words.app"
mkdir -p "$app/Contents/MacOS"
cp "$repo/src/ui/BoloLive.plist" "$app/Contents/Info.plist"
cp "$repo/src/ui/BoloLive.swift" "$work/BoloLive.swift"
( cd "$work" && swiftc -O -module-name BoloLive BoloLive.swift -o bolo-live )
mv "$work/bolo-live" "$app/Contents/MacOS/bolo-live"
codesign --force -s - "$app" 2>/dev/null
rm -rf "$1/Bolo Live Words.app"
mv "$app" "$1/"
