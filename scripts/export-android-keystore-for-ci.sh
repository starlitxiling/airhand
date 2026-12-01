#!/usr/bin/env bash
# Manage the persistent Android release PKCS12 keystore and safely export or
# upload the GitHub Actions Secrets required by .github/workflows/build.yml:
#   - ANDROID_KEYSTORE_BASE64
#   - ANDROID_KEYSTORE_PASSWORD
#   - ANDROID_KEY_ALIAS
#
# Usage:
#   ./scripts/export-android-keystore-for-ci.sh                     # interactive (upload or print)
#   ./scripts/export-android-keystore-for-ci.sh --init-only         # create keystore if missing; print only public cert info
#   ./scripts/export-android-keystore-for-ci.sh --upload            # upload directly via `gh secret set`
#   ./scripts/export-android-keystore-for-ci.sh --upload --repo owner/repo
#   ./scripts/export-android-keystore-for-ci.sh --print             # print secrets to stdout
#   ./scripts/export-android-keystore-for-ci.sh --keystore <path> --pass-file <path> --alias <name>
set -euo pipefail

umask 077

KEYSTORE="${AIRHAND_ANDROID_KEYSTORE:-$HOME/.config/airhand-codesign/android-release.p12}"
PASS_FILE="${AIRHAND_ANDROID_PASS_FILE:-$HOME/.config/airhand-codesign/android-pass}"
ALIAS="${AIRHAND_ANDROID_KEY_ALIAS:-airhand}"

MODE=""
GH_REPO=""

usage() {
  sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'
}

set_mode() {
  local new_mode="$1"
  if [[ -n "$MODE" && "$MODE" != "$new_mode" ]]; then
    echo "error: conflicting mode options (--$MODE and --$new_mode)" >&2
    exit 1
  fi
  MODE="$new_mode"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --init-only)
      set_mode "init-only"
      shift
      ;;
    --upload)
      set_mode "upload"
      shift
      ;;
    --print)
      set_mode "print"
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
    --keystore)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "error: --keystore requires a path argument" >&2
        exit 1
      fi
      KEYSTORE="$2"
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
    --alias)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "error: --alias requires a key alias argument" >&2
        exit 1
      fi
      ALIAS="$2"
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

for cmd in openssl base64 stat dd chmod tr; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "error: required command not found: $cmd" >&2
    exit 1
  fi
done

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/airhand-android-keystore.XXXXXX")"
TMP_KEY="$TMP_DIR/release.key"
TMP_CERT="$TMP_DIR/release.crt"
TMP_P12="$TMP_DIR/release.p12"
TMP_PASS="$TMP_DIR/release.pass"
TMP_B64="$TMP_DIR/release.p12.b64"

shred_and_remove() {
  local target="$1"
  if [[ -f "$target" ]]; then
    local size
    size="$(stat -f%z "$target" 2>/dev/null || stat -c%s "$target" 2>/dev/null || echo 0)"
    if [[ "$size" -gt 0 ]]; then
      dd if=/dev/urandom of="$target" bs="$size" count=1 conv=notrunc status=none 2>/dev/null || true
      dd if=/dev/zero of="$target" bs="$size" count=1 conv=notrunc status=none 2>/dev/null || true
    fi
    rm -f "$target"
  fi
}

cleanup() {
  shred_and_remove "$TMP_KEY"
  shred_and_remove "$TMP_CERT"
  shred_and_remove "$TMP_P12"
  shred_and_remove "$TMP_PASS"
  shred_and_remove "$TMP_B64"
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

if [[ -f "$KEYSTORE" ]]; then
  # Never overwrite an existing keystore so signing continuity cannot be lost.
  echo "Using existing Android release keystore: $KEYSTORE" >&2
  if [[ ! -f "$PASS_FILE" || ! -s "$PASS_FILE" ]]; then
    echo "error: keystore exists at $KEYSTORE, but password file is missing or empty at $PASS_FILE" >&2
    exit 1
  fi
elif [[ -e "$KEYSTORE" ]]; then
  echo "error: $KEYSTORE exists and is not a regular file" >&2
  exit 1
else
  if [[ -e "$PASS_FILE" ]]; then
    echo "error: refusing to overwrite existing password file at $PASS_FILE while keystore $KEYSTORE is missing" >&2
    exit 1
  fi

  mkdir -p "$(dirname "$KEYSTORE")" "$(dirname "$PASS_FILE")"

  echo "Generating persistent 25-year RSA-2048 Android release keystore..." >&2
  printf '%s' "$(openssl rand -hex 16)" > "$TMP_PASS"
  chmod 600 "$TMP_PASS"

  openssl req -x509 \
    -newkey rsa:2048 \
    -nodes \
    -keyout "$TMP_KEY" \
    -out "$TMP_CERT" \
    -days 9125 \
    -sha256 \
    -subj "/CN=Airhand Release/O=Airhand/C=CN" \
    2>/dev/null

  # Export with AES-256-CBC + SHA-256 MAC for JDK 17 / Android apksigner compatibility.
  openssl pkcs12 -export \
    -inkey "$TMP_KEY" \
    -in "$TMP_CERT" \
    -name "$ALIAS" \
    -certpbe AES-256-CBC \
    -keypbe AES-256-CBC \
    -macalg sha256 \
    -out "$TMP_P12" \
    -passout "file:$TMP_PASS"

  shred_and_remove "$TMP_KEY"
  shred_and_remove "$TMP_CERT"

  if [[ ! -s "$TMP_P12" ]]; then
    echo "error: generated PKCS12 keystore is empty" >&2
    exit 1
  fi

  # Verify the generated keystore before installing it into its persistent path.
  if ! openssl pkcs12 -in "$TMP_P12" -passin "file:$TMP_PASS" -nokeys -clcerts 2>/dev/null \
    | openssl x509 -noout -fingerprint -sha256 >/dev/null; then
    echo "error: generated PKCS12 keystore failed read-back verification" >&2
    exit 1
  fi

  if [[ -e "$KEYSTORE" || -e "$PASS_FILE" ]]; then
    echo "error: refusing to overwrite existing keystore or password file" >&2
    exit 1
  fi

  mv -n "$TMP_PASS" "$PASS_FILE"
  mv -n "$TMP_P12" "$KEYSTORE"
  chmod 600 "$PASS_FILE" "$KEYSTORE"
  echo "Created persistent Android release keystore: $KEYSTORE" >&2
fi

CERT_INFO="$(openssl pkcs12 -in "$KEYSTORE" -passin "file:$PASS_FILE" -nokeys -clcerts 2>/dev/null \
  | openssl x509 -noout -fingerprint -sha256 -subject -dates)"
if [[ -z "$CERT_INFO" ]]; then
  echo "error: failed to verify certificate in $KEYSTORE with password from $PASS_FILE" >&2
  exit 1
fi

echo "Android release keystore: $KEYSTORE" >&2
echo "Key alias: $ALIAS" >&2
printf '%s\n' "$CERT_INFO" >&2

if [[ "$MODE" == "init-only" ]]; then
  exit 0
fi

base64 < "$KEYSTORE" | tr -d '\r\n' > "$TMP_B64"
if [[ ! -s "$TMP_B64" ]]; then
  echo "error: base64 encoding failed" >&2
  exit 1
fi

KEYSTORE_PASS="$(tr -d '\r\n' < "$PASS_FILE")"
if [[ -z "$KEYSTORE_PASS" ]]; then
  echo "error: password file is empty: $PASS_FILE" >&2
  exit 1
fi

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

  upload_secret ANDROID_KEYSTORE_BASE64 < "$TMP_B64"
  printf '%s' "$KEYSTORE_PASS" | upload_secret ANDROID_KEYSTORE_PASSWORD
  printf '%s' "$ALIAS" | upload_secret ANDROID_KEY_ALIAS
  unset KEYSTORE_PASS

  echo "Uploaded GitHub Actions secrets successfully:" >&2
  echo "  - ANDROID_KEYSTORE_BASE64" >&2
  echo "  - ANDROID_KEYSTORE_PASSWORD" >&2
  echo "  - ANDROID_KEY_ALIAS ($ALIAS)" >&2
else
  echo "WARNING: Secret values will be printed below. Do not commit them and clear your terminal scrollback afterwards." >&2
  echo ""
  echo "ANDROID_KEY_ALIAS:"
  printf '%s\n' "$ALIAS"
  echo ""
  echo "ANDROID_KEYSTORE_PASSWORD:"
  printf '%s\n' "$KEYSTORE_PASS"
  echo ""
  echo "ANDROID_KEYSTORE_BASE64:"
  cat "$TMP_B64"
  echo ""
  unset KEYSTORE_PASS
fi
