#!/usr/bin/env bash
# Build, sign (with a stable local Code Signing certificate when available), and optionally deploy Airhand.app on macOS.
#
# Usage:
#   ./scripts/build-macos-signed.sh                         # build + sign bundle
#   ./scripts/build-macos-signed.sh --deploy                # build + sign + replace /Applications/Airhand.app
#   ./scripts/build-macos-signed.sh --sign-only --deploy    # re-sign existing bundle + deploy locally
#   ./scripts/build-macos-signed.sh --deploy-ssh <host>     # also deploy to a remote Mac over SSH
#   ./scripts/build-macos-signed.sh --deploy --upgrade-hal-driver  # also upgrade /Library/Audio/Plug-Ins/HAL/AirhandAudio.driver (sudo)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

SIGN_ID="${AIRHAND_SIGNING_IDENTITY:-Airhand Local Dev}"
KEYCHAIN="${AIRHAND_CODESIGN_KEYCHAIN:-$HOME/Library/Keychains/airhand-codesign.keychain-db}"
PASS_FILE="${AIRHAND_CODESIGN_PASS_FILE:-$HOME/.config/airhand-codesign/pass}"
ENTITLEMENTS="$REPO_ROOT/client/src-tauri/Entitlements.plist"
APP_BUNDLE="$REPO_ROOT/client/src-tauri/target/release/bundle/macos/Airhand.app"

SIGN_ONLY=0
DEPLOY_LOCAL=0
DEPLOY_SSH=""
UPGRADE_HAL=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --sign-only)
      SIGN_ONLY=1
      shift
      ;;
    --deploy)
      DEPLOY_LOCAL=1
      shift
      ;;
    --upgrade-hal-driver)
      UPGRADE_HAL=1
      shift
      ;;
    --deploy-ssh)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "error: --deploy-ssh requires a host argument" >&2
        exit 1
      fi
      DEPLOY_SSH="$2"
      shift 2
      ;;
    -h|--help)
      sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      exit 1
      ;;
  esac
done

if [[ "$SIGN_ONLY" -eq 0 ]]; then
  (cd "$REPO_ROOT/client" && npm run tauri build -- --config src-tauri/tauri.macos.conf.json --bundles app)
  HOST_ARCH="$(uname -m)"
  "$REPO_ROOT/scripts/build-macos-audio-driver.sh" --arch "$HOST_ARCH"
  mkdir -p "$APP_BUNDLE/Contents/PlugIns"
  rm -rf "$APP_BUNDLE/Contents/PlugIns/AirhandAudio.driver"
  ditto "$REPO_ROOT/client/src-tauri/target/macos-audio-driver/AirhandAudio.driver" "$APP_BUNDLE/Contents/PlugIns/AirhandAudio.driver"
fi

if [[ ! -d "$APP_BUNDLE" ]]; then
  echo "error: bundle not found at $APP_BUNDLE (run without --sign-only first)" >&2
  exit 1
fi

DRIVER_BUNDLE="$APP_BUNDLE/Contents/PlugIns/AirhandAudio.driver"

if [[ -f "$KEYCHAIN" ]]; then
  if [[ -f "$PASS_FILE" ]]; then
    security unlock-keychain -p "$(cat "$PASS_FILE")" "$KEYCHAIN"
  fi
  if [[ -d "$DRIVER_BUNDLE" ]]; then
    codesign --force --timestamp=none --options runtime \
      --keychain "$KEYCHAIN" \
      --sign "$SIGN_ID" \
      "$DRIVER_BUNDLE"
  fi
  codesign --force --timestamp=none --options runtime \
    --entitlements "$ENTITLEMENTS" \
    --keychain "$KEYCHAIN" \
    --sign "$SIGN_ID" \
    "$APP_BUNDLE"
elif security find-identity -p codesigning 2>/dev/null | grep -Fq "\"$SIGN_ID\""; then
  if [[ -d "$DRIVER_BUNDLE" ]]; then
    codesign --force --timestamp=none --options runtime \
      --sign "$SIGN_ID" \
      "$DRIVER_BUNDLE"
  fi
  codesign --force --timestamp=none --options runtime \
    --entitlements "$ENTITLEMENTS" \
    --sign "$SIGN_ID" \
    "$APP_BUNDLE"
else
  echo "warning: signing identity '$SIGN_ID' not found; falling back to ad-hoc signature '-'" >&2
  if [[ -d "$DRIVER_BUNDLE" ]]; then
    codesign --force --options runtime --sign - "$DRIVER_BUNDLE"
  fi
  codesign --force --options runtime \
    --entitlements "$ENTITLEMENTS" \
    --sign - \
    "$APP_BUNDLE"
fi

if [[ -d "$DRIVER_BUNDLE" ]]; then
  codesign --verify --strict --verbose=2 "$DRIVER_BUNDLE"
fi
codesign --verify --deep --strict --verbose=2 "$APP_BUNDLE"
echo "Signed bundle: $(codesign -dr - "$APP_BUNDLE" 2>&1 | tail -n 1)"

if [[ "$DEPLOY_LOCAL" -eq 1 ]]; then
  pkill -f '/Airhand\.app/Contents/MacOS/airhand$' || true
  sleep 1
  rm -rf /Applications/Airhand.app
  ditto "$APP_BUNDLE" /Applications/Airhand.app
  codesign --verify --deep --strict /Applications/Airhand.app
  BUNDLED_DRV_VER="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$DRIVER_BUNDLE/Contents/Info.plist" 2>/dev/null || true)"
  INSTALLED_DRV="/Library/Audio/Plug-Ins/HAL/AirhandAudio.driver"
  if [[ "$UPGRADE_HAL" -eq 1 && -d "$DRIVER_BUNDLE" ]]; then
    sudo mkdir -p /Library/Audio/Plug-Ins/HAL
    sudo rm -rf "$INSTALLED_DRV"
    sudo ditto --noextattr "$DRIVER_BUNDLE" "$INSTALLED_DRV"
    sudo chown -R root:wheel "$INSTALLED_DRV"
    sudo chmod -R go-w "$INSTALLED_DRV"
    sudo killall -9 coreaudiod || true
    echo "Upgraded local $INSTALLED_DRV to v${BUNDLED_DRV_VER}"
  elif [[ -d "$INSTALLED_DRV" ]]; then
    INSTALLED_DRV_VER="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$INSTALLED_DRV/Contents/Info.plist" 2>/dev/null || true)"
    if [[ -n "$BUNDLED_DRV_VER" && "$INSTALLED_DRV_VER" != "$BUNDLED_DRV_VER" ]]; then
      echo "WARNING: local $INSTALLED_DRV is v${INSTALLED_DRV_VER:-unknown} (bundled is v${BUNDLED_DRV_VER}). Upgrade via Airhand tray/settings or --upgrade-hal-driver so System Default Input can auto-switch." >&2
    fi
  fi
  open -a /Applications/Airhand.app
  echo "Deployed to local /Applications/Airhand.app"
fi

if [[ -n "$DEPLOY_SSH" ]]; then
  tar -C "$(dirname "$APP_BUNDLE")" -czf - Airhand.app | ssh "$DEPLOY_SSH" '
    set -euo pipefail
    TMP_DIR="$(mktemp -d)"
    trap "rm -rf \"$TMP_DIR\"" EXIT
    tar -C "$TMP_DIR" -xzf -
    codesign --verify --deep --strict "$TMP_DIR/Airhand.app"
    pkill -f '/Airhand\.app/Contents/MacOS/airhand$' || true
    sleep 1
    rm -rf /Applications/Airhand.app
    ditto "$TMP_DIR/Airhand.app" /Applications/Airhand.app
    xattr -dr com.apple.quarantine /Applications/Airhand.app 2>/dev/null || true
    codesign --verify --deep --strict /Applications/Airhand.app
    BUNDLED_DRV_VER="$(/usr/libexec/PlistBuddy -c "Print :CFBundleShortVersionString" /Applications/Airhand.app/Contents/PlugIns/AirhandAudio.driver/Contents/Info.plist 2>/dev/null || true)"
    INSTALLED_DRV="/Library/Audio/Plug-Ins/HAL/AirhandAudio.driver"
    if [[ -d "$INSTALLED_DRV" ]]; then
      INSTALLED_DRV_VER="$(/usr/libexec/PlistBuddy -c "Print :CFBundleShortVersionString" "$INSTALLED_DRV/Contents/Info.plist" 2>/dev/null || true)"
      if [[ -n "$BUNDLED_DRV_VER" && "$INSTALLED_DRV_VER" != "$BUNDLED_DRV_VER" ]]; then
        echo "WARNING: remote $INSTALLED_DRV is v${INSTALLED_DRV_VER:-unknown} (bundled is v${BUNDLED_DRV_VER}). Upgrade via Airhand tray/settings so System Default Input can auto-switch." >&2
      fi
    fi
    open -a /Applications/Airhand.app
  '
  echo "Deployed to $DEPLOY_SSH:/Applications/Airhand.app"
fi
