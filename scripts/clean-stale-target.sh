#!/usr/bin/env bash
# Reclaim disk space from stale Rust build artifacts across Airhand's Cargo workspaces
# without forcing a full rebuild of active third-party dependencies.
#
# Usage:
#   ./scripts/clean-stale-target.sh [--days <N>] [--first-party-only]
set -euo pipefail

DAYS=7
FIRST_PARTY_ONLY=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --days)
      DAYS="$2"
      shift 2
      ;;
    --first-party-only)
      FIRST_PARTY_ONLY=1
      shift
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

echo "Before cleanup:"
du -sh "$REPO_ROOT/target" "$REPO_ROOT/client/src-tauri/target" "$REPO_ROOT/web/target" "$REPO_ROOT/android/native/target" 2>/dev/null || true

# 1. Drop stale first-party package artifacts (keeps third-party deps warm).
if [[ -d "$REPO_ROOT/client/src-tauri/target" ]]; then
  (cd "$REPO_ROOT/client/src-tauri" && cargo clean -p airhand -p airhand-proto -p airhand-link 2>/dev/null || true)
fi
if [[ -d "$REPO_ROOT/target" ]]; then
  (cd "$REPO_ROOT" && cargo clean -p airhand-proto -p airhand-link -p airhand-server 2>/dev/null || true)
fi

# 2. Remove incremental session caches and unaccessed deps older than $DAYS days.
if [[ "$FIRST_PARTY_ONLY" -eq 0 ]]; then
  for tdir in \
    "$REPO_ROOT/target" \
    "$REPO_ROOT/client/src-tauri/target" \
    "$REPO_ROOT/web/target" \
    "$REPO_ROOT/android/native/target"; do
    [[ -d "$tdir" ]] || continue
    find "$tdir" -path "*/incremental/*" -maxdepth 4 -mtime "+$DAYS" -exec rm -rf {} + 2>/dev/null || true
    find "$tdir" -path "*/deps/*" -maxdepth 4 -type f -mtime "+$DAYS" -delete 2>/dev/null || true
  done
fi

echo "After cleanup:"
du -sh "$REPO_ROOT/target" "$REPO_ROOT/client/src-tauri/target" "$REPO_ROOT/web/target" "$REPO_ROOT/android/native/target" 2>/dev/null || true
