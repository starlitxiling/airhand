#!/usr/bin/env bash
# Safely export the local macOS code signing identity into a password-protected
# temporary .p12, base64-encode it, and either upload or print the GitHub
# Actions Secrets required by .github/workflows/build.yml:
#   - MACOS_CERT_P12_BASE64
#   - MACOS_CERT_P12_PASSWORD
#   - MACOS_SIGNING_IDENTITY
#
# Usage:
#   ./scripts/export-macos-cert-for-ci.sh                     # interactive (upload or print)
#   ./scripts/export-macos-cert-for-ci.sh --upload            # upload directly via `gh secret set`
#   ./scripts/export-macos-cert-for-ci.sh --upload --repo owner/repo
#   ./scripts/export-macos-cert-for-ci.sh --print             # print secrets to stdout
#   ./scripts/export-macos-cert-for-ci.sh --keychain <path> --identity <name>
set -euo pipefail

umask 077

SIGN_ID="${AIRHAND_SIGNING_IDENTITY:-Airhand Local Dev}"
KEYCHAIN="${AIRHAND_CODESIGN_KEYCHAIN:-$HOME/Library/Keychains/airhand-codesign.keychain-db}"
PASS_FILE="${AIRHAND_CODESIGN_PASS_FILE:-$HOME/.config/airhand-codesign/pass}"

MODE=""
GH_REPO=""

usage() {
  sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --upload)
      MODE="upload"
      shift
      ;;
    --print)
      MODE="print"
      shift
      ;;
    --repo)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "error: --repo requires an <owner/repo> argument" >&2
        exit 1
      fi
      GH_REPO="$2"
      shift 2
      ;;
    --keychain)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "error: --keychain requires a path argument" >&2
        exit 1
      fi
      KEYCHAIN="$2"
      shift 2
      ;;
    --pass-file)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "error: --pass-file requires a path argument" >&2
        exit 1
      fi
      PASS_FILE="$2"
      shift 2
      ;;
    --identity)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "error: --identity requires a signing identity name" >&2
        exit 1
      fi
      SIGN_ID="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "error: this script must be run on macOS" >&2
  exit 1
fi

for cmd in security openssl base64 stat dd; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "error: required command not found: $cmd" >&2
    exit 1
  fi
done

if [[ ! -f "$KEYCHAIN" ]]; then
  echo "error: keychain not found at $KEYCHAIN" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/airhand-cert-export.XXXXXX")"
P12_FILE="$TMP_DIR/cert.p12"
B64_FILE="$TMP_DIR/cert.p12.b64"

shred_and_remove() {
  local target="$1"
  if [[ -f "$target" ]]; then
    local size
    size="$(stat -f%z "$target" 2>/dev/null || echo 0)"
    if [[ "$size" -gt 0 ]]; then
      dd if=/dev/urandom of="$target" bs="$size" count=1 conv=notrunc status=none 2>/dev/null || true
      dd if=/dev/zero of="$target" bs="$size" count=1 conv=notrunc status=none 2>/dev/null || true
    fi
    rm -f "$target"
  fi
}

cleanup() {
  shred_and_remove "$P12_FILE"
  shred_and_remove "$B64_FILE"
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

if [[ -f "$PASS_FILE" ]]; then
  KC_PASS="$(cat "$PASS_FILE")"
  security unlock-keychain -p "$KC_PASS" "$KEYCHAIN"
  unset KC_PASS
elif [[ -t 0 ]]; then
  echo "Unlocking keychain: $KEYCHAIN" >&2
  read -r -s -p "Keychain password: " KC_PASS
  echo "" >&2
  security unlock-keychain -p "$KC_PASS" "$KEYCHAIN"
  unset KC_PASS
else
  echo "error: keychain password file not found at $PASS_FILE and stdin is not interactive" >&2
  exit 1
fi

IDENTITY_LIST="$(security find-identity -p codesigning "$KEYCHAIN" 2>/dev/null || true)"
if ! printf '%s\n' "$IDENTITY_LIST" | grep -Fq "\"$SIGN_ID\""; then
  echo "error: codesigning identity '$SIGN_ID' not found in $KEYCHAIN" >&2
  echo "Available codesigning identities in $KEYCHAIN:" >&2
  printf '%s\n' "$IDENTITY_LIST" >&2
  exit 1
fi

P12_PASSWORD="$(openssl rand -hex 24)"

echo "Exporting identity '$SIGN_ID' from $KEYCHAIN to temporary .p12..." >&2
security export \
  -k "$KEYCHAIN" \
  -t identities \
  -f pkcs12 \
  -P "$P12_PASSWORD" \
  -o "$P12_FILE"

if [[ ! -s "$P12_FILE" ]]; then
  echo "error: exported .p12 file is empty" >&2
  exit 1
fi

base64 < "$P12_FILE" | tr -d '\n' > "$B64_FILE"
if [[ ! -s "$B64_FILE" ]]; then
  echo "error: base64 encoding failed" >&2
  exit 1
fi

# Shred raw .p12 immediately once base64 copy exists.
shred_and_remove "$P12_FILE"

if [[ -z "$MODE" ]]; then
  if [[ -t 0 ]]; then
    if command -v gh >/dev/null 2>&1; then
      read -r -p "Upload secrets directly via 'gh secret set'? [Y/n]: " reply
      case "$reply" in
        ""|y|Y|yes|YES)
          MODE="upload"
          ;;
        *)
          MODE="print"
          ;;
      esac
    else
      echo "Note: 'gh' CLI not found; printing secrets to stdout." >&2
      MODE="print"
    fi
  else
    MODE="print"
  fi
fi

upload_secret() {
  local name="$1"
  if [[ -n "$GH_REPO" ]]; then
    gh secret set "$name" --repo "$GH_REPO"
  else
    gh secret set "$name"
  fi
}

if [[ "$MODE" == "upload" ]]; then
  if ! command -v gh >/dev/null 2>&1; then
    echo "error: 'gh' CLI is required for --upload (install via: brew install gh)" >&2
    exit 1
  fi
  if ! gh auth status >/dev/null 2>&1; then
    echo "error: 'gh' is not authenticated (run: gh auth login)" >&2
    exit 1
  fi

  upload_secret MACOS_CERT_P12_BASE64 < "$B64_FILE"
  printf '%s' "$P12_PASSWORD" | upload_secret MACOS_CERT_P12_PASSWORD
  printf '%s' "$SIGN_ID" | upload_secret MACOS_SIGNING_IDENTITY

  echo "Uploaded GitHub Actions secrets successfully:" >&2
  echo "  - MACOS_CERT_P12_BASE64" >&2
  echo "  - MACOS_CERT_P12_PASSWORD" >&2
  echo "  - MACOS_SIGNING_IDENTITY ($SIGN_ID)" >&2
else
  echo "WARNING: Secret values will be printed below. Do not commit them and clear your terminal scrollback afterwards." >&2
  echo ""
  echo "MACOS_SIGNING_IDENTITY:"
  printf '%s\n' "$SIGN_ID"
  echo ""
  echo "MACOS_CERT_P12_PASSWORD:"
  printf '%s\n' "$P12_PASSWORD"
  echo ""
  echo "MACOS_CERT_P12_BASE64:"
  cat "$B64_FILE"
  echo ""
fi
