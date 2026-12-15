#!/usr/bin/env bash
# Build the macOS CoreAudio AudioServerPlugIn bundle `AirhandAudio.driver` for Airhand.
#
# Usage:
#   ./scripts/build-macos-audio-driver.sh [--arch arm64|x86_64|universal] [--out <dir>]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
SRC_DIR="$REPO_ROOT/client/src-tauri/macos/AirhandAudio"
OUT_DIR="$REPO_ROOT/client/src-tauri/target/macos-audio-driver"
ARCH="arm64"
MIN_MACOS="${MACOSX_DEPLOYMENT_TARGET:-13.0}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --arch)
      ARCH="$2"
      shift 2
      ;;
    --out)
      OUT_DIR="$2"
      shift 2
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

BUNDLE="$OUT_DIR/AirhandAudio.driver"
rm -rf "$BUNDLE"
mkdir -p "$BUNDLE/Contents/MacOS"

CFLAGS=(
  -std=gnu11
  -O2
  -Wall
  -Wextra
  -Werror
  -fvisibility=hidden
  -bundle
  -framework CoreFoundation
  -framework CoreAudio
  -framework Security
)

build_slice() {
  local slice_arch="$1"
  local out_bin="$2"
  clang \
    -target "${slice_arch}-apple-macos${MIN_MACOS}" \
    "${CFLAGS[@]}" \
    "$SRC_DIR/AirhandAudioCore.c" \
    "$SRC_DIR/AirhandAudioAuth.c" \
    "$SRC_DIR/AirhandAudio.c" \
    -o "$out_bin"
}

if [[ "$ARCH" == "universal" ]]; then
  TMP_ARM="$OUT_DIR/AirhandAudio.arm64"
  TMP_X64="$OUT_DIR/AirhandAudio.x86_64"
  build_slice arm64 "$TMP_ARM"
  build_slice x86_64 "$TMP_X64"
  lipo -create -output "$BUNDLE/Contents/MacOS/AirhandAudio" "$TMP_ARM" "$TMP_X64"
  rm -f "$TMP_ARM" "$TMP_X64"
else
  build_slice "$ARCH" "$BUNDLE/Contents/MacOS/AirhandAudio"
fi

cp "$SRC_DIR/Info.plist" "$BUNDLE/Contents/Info.plist"
chmod 755 "$BUNDLE/Contents/MacOS/AirhandAudio"
chmod 644 "$BUNDLE/Contents/Info.plist"

echo "Built $BUNDLE ($(lipo -archs "$BUNDLE/Contents/MacOS/AirhandAudio"))"
