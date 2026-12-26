#!/bin/sh
# Builds the Parakeet helper into <dir>/bolo-parakeet (Macs with Apple silicon, macOS 14 or later).
# Downloads FluidAudio, https://github.com/FluidInference/FluidAudio, in exactly this version.
set -eu
version=v0.18.8
commit=7e73ea3099706a21cf06e478c4440d1e9cdd0830

[ $# -eq 1 ] || { echo "usage: build-parakeet.sh <dir>" >&2; exit 2; }
repo="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$1"
work="$(mktemp -d "${TMPDIR:-/tmp}/bolo-parakeet.XXXXXX")"
trap 'rm -rf "$work"' EXIT
fluid="$work/FluidAudio"
git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$version" --filter=blob:none --sparse \
    https://github.com/FluidInference/FluidAudio.git "$fluid"
[ "$(git -C "$fluid" rev-parse HEAD)" = "$commit" ] || { echo "FluidAudio $version has changed" >&2; exit 1; }
git -C "$fluid" sparse-checkout set Sources/FluidAudio Sources/FastClusterWrapper Sources/MachTaskSelfWrapper
git -C "$fluid" apply "$repo/src/stt/parakeet/fluidaudio.patch"
rm -f "$fluid"/Package@swift-*.swift
cp "$repo/src/stt/parakeet/Package.swift" "$fluid/Package.swift"
mkdir "$fluid/Sources/bolo-parakeet"
cp "$repo/src/stt/parakeet/main.swift" "$fluid/Sources/bolo-parakeet/main.swift"
swift build --package-path "$fluid" -c release --product bolo-parakeet --disable-index-store -Xswiftc -gnone \
    > "$work/build.log" 2>&1 || { grep -A3 "error:" "$work/build.log" >&2 || tail -20 "$work/build.log" >&2; exit 1; }
strip "$fluid/.build/release/bolo-parakeet"
codesign --force -s - "$fluid/.build/release/bolo-parakeet" 2>/dev/null
mv "$fluid/.build/release/bolo-parakeet" "$1/bolo-parakeet"
