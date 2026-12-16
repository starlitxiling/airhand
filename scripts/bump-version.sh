#!/usr/bin/env bash
# Bump the Airhand product version across all Cargo, Tauri, npm, and Android
# manifests, auto-increment Android appVersionCode (unless overridden), and
# refresh all tracked Cargo.lock files without upgrading external dependencies.
#
# Usage:
#   ./scripts/bump-version.sh <X.Y.Z> [--android-code <N>]
#
# Examples:
#   ./scripts/bump-version.sh 0.3.2
#   ./scripts/bump-version.sh 0.4.0 --android-code 12
set -euo pipefail

usage() {
  sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'
}

NEW_VERSION=""
ANDROID_CODE=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --android-code)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "error: --android-code requires a positive integer argument" >&2
        exit 1
      fi
      ANDROID_CODE="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
    *)
      if [[ -n "$NEW_VERSION" ]]; then
        echo "error: unexpected extra argument: $1" >&2
        usage >&2
        exit 1
      fi
      NEW_VERSION="$1"
      shift
      ;;
  esac
done

if [[ -z "$NEW_VERSION" ]]; then
  echo "error: missing required <X.Y.Z> version argument" >&2
  usage >&2
  exit 1
fi

if [[ ! "$NEW_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "error: version must be strict SemVer X.Y.Z (got '$NEW_VERSION'; prerelease/custom suffixes are not allowed)" >&2
  exit 1
fi

if [[ -n "$ANDROID_CODE" && ! "$ANDROID_CODE" =~ ^[1-9][0-9]*$ ]]; then
  echo "error: --android-code must be a positive integer (got '$ANDROID_CODE')" >&2
  exit 1
fi

for cmd in python3 cargo; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "error: required command not found: $cmd" >&2
    exit 1
  fi
done

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

SUMMARY="$(python3 - "$REPO_ROOT" "$NEW_VERSION" "$ANDROID_CODE" <<'PY'
import json
import pathlib
import re
import sys

try:
    import tomllib
except ImportError:
    tomllib = None

repo_root = pathlib.Path(sys.argv[1])
new_version = sys.argv[2]
explicit_code = int(sys.argv[3]) if sys.argv[3] else None

updated_files = []
skipped_workspace_files = []
old_versions = set()


def update_cargo_toml(rel_path: str, section: str, allow_workspace: bool = False) -> None:
    path = repo_root / rel_path
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines(keepends=True)

    in_section = False
    found_version = False
    uses_workspace = False
    old_ver = None

    section_re = re.compile(r"^\s*\[([^\]]+)\]\s*(?:#.*)?$")
    ws_ver_re = re.compile(r"^\s*version\.workspace\s*=\s*true\s*(?:#.*)?$")
    ver_re = re.compile(r'^(\s*version\s*=\s*)"([^"]+)"(\s*(?:#.*)?\r?\n?)$')

    new_lines = []
    for line in lines:
        sec_m = section_re.match(line)
        if sec_m:
            in_section = sec_m.group(1).strip() == section
            new_lines.append(line)
            continue

        if in_section:
            if allow_workspace and ws_ver_re.match(line):
                uses_workspace = True
                new_lines.append(line)
                continue

            ver_m = ver_re.match(line)
            if ver_m:
                if found_version:
                    raise RuntimeError(f"multiple version entries in [{section}] of {rel_path}")
                found_version = True
                old_ver = ver_m.group(2)
                old_versions.add(old_ver)
                new_lines.append(f'{ver_m.group(1)}"{new_version}"{ver_m.group(3)}')
                continue

        new_lines.append(line)

    if uses_workspace and not found_version:
        skipped_workspace_files.append(rel_path)
        return

    if not found_version:
        raise RuntimeError(f"could not find version in [{section}] of {rel_path}")

    updated_text = "".join(new_lines)
    if tomllib is not None:
        parsed = tomllib.loads(updated_text)
        target = parsed
        for part in section.split("."):
            target = target[part]
        if target.get("version") != new_version:
            raise RuntimeError(f"TOML verification failed for {rel_path}")

    path.write_text(updated_text, encoding="utf-8")
    updated_files.append(f"{rel_path} ({old_ver} -> {new_version})")


def update_simple_json(rel_path: str) -> None:
    path = repo_root / rel_path
    text = path.read_text(encoding="utf-8")
    data = json.loads(text)
    old_ver = data.get("version")
    if not isinstance(old_ver, str):
        raise RuntimeError(f"missing string 'version' in {rel_path}")
    old_versions.add(old_ver)

    pattern = re.compile(r'^([ \t]*"version"\s*:\s*)"([^"]+)"', re.MULTILINE)
    updated_text, count = pattern.subn(rf'\1"{new_version}"', text, count=1)
    if count != 1:
        raise RuntimeError(f"failed to replace top-level version in {rel_path}")

    verified = json.loads(updated_text)
    if verified.get("version") != new_version:
        raise RuntimeError(f"JSON verification failed for {rel_path}")

    path.write_text(updated_text, encoding="utf-8")
    updated_files.append(f"{rel_path} ({old_ver} -> {new_version})")


def update_package_lock(rel_path: str) -> None:
    path = repo_root / rel_path
    text = path.read_text(encoding="utf-8")
    data = json.loads(text)
    old_root_ver = data.get("version")
    root_pkg = data.get("packages", {}).get("", {})
    old_pkg_ver = root_pkg.get("version")
    if not isinstance(old_root_ver, str) or not isinstance(old_pkg_ver, str):
        raise RuntimeError(f"missing root or packages[''] version in {rel_path}")
    old_versions.add(old_root_ver)
    old_versions.add(old_pkg_ver)

    top_pattern = re.compile(r'^(  "version"\s*:\s*)"([^"]+)"', re.MULTILINE)
    updated_text, top_count = top_pattern.subn(rf'\1"{new_version}"', text, count=1)
    if top_count != 1:
        raise RuntimeError(f"failed to replace top-level version in {rel_path}")

    pkg_pattern = re.compile(
        r'("packages"\s*:\s*\{\r?\n\s*""\s*:\s*\{[^{}]*?"version"\s*:\s*)"([^"]+)"',
        re.DOTALL,
    )
    updated_text, pkg_count = pkg_pattern.subn(rf'\1"{new_version}"', updated_text, count=1)
    if pkg_count != 1:
        raise RuntimeError(f"failed to replace packages[''].version in {rel_path}")

    verified = json.loads(updated_text)
    if (
        verified.get("version") != new_version
        or verified.get("packages", {}).get("", {}).get("version") != new_version
    ):
        raise RuntimeError(f"JSON verification failed for {rel_path}")

    path.write_text(updated_text, encoding="utf-8")
    updated_files.append(f"{rel_path} ({old_root_ver} -> {new_version})")


def update_android_gradle(rel_path: str) -> tuple[int, int]:
    path = repo_root / rel_path
    text = path.read_text(encoding="utf-8")

    ver_pattern = re.compile(r'^(val\s+appVersion\s*=\s*)"([^"]+)"', re.MULTILINE)
    ver_m = ver_pattern.search(text)
    if not ver_m:
        raise RuntimeError(f"could not find val appVersion in {rel_path}")
    old_ver = ver_m.group(2)
    old_versions.add(old_ver)

    code_pattern = re.compile(r"^(val\s+appVersionCode\s*=\s*)([0-9]+)", re.MULTILINE)
    code_m = code_pattern.search(text)
    if not code_m:
        raise RuntimeError(f"could not find val appVersionCode in {rel_path}")
    old_code = int(code_m.group(2))
    new_code = explicit_code if explicit_code is not None else old_code + 1

    updated_text, ver_count = ver_pattern.subn(rf'\1"{new_version}"', text, count=1)
    updated_text, code_count = code_pattern.subn(rf"\g<1>{new_code}", updated_text, count=1)
    if ver_count != 1 or code_count != 1:
        raise RuntimeError(f"failed to update appVersion/appVersionCode in {rel_path}")

    path.write_text(updated_text, encoding="utf-8")
    updated_files.append(
        f"{rel_path} ({old_ver} -> {new_version}, appVersionCode {old_code} -> {new_code})"
    )
    return old_code, new_code


update_cargo_toml("Cargo.toml", "workspace.package", allow_workspace=False)
update_cargo_toml("crates/airhand-proto/Cargo.toml", "package", allow_workspace=True)
update_cargo_toml("crates/airhand-link/Cargo.toml", "package", allow_workspace=True)
update_cargo_toml("client/src-tauri/Cargo.toml", "package", allow_workspace=False)
update_simple_json("client/src-tauri/tauri.conf.json")
update_simple_json("client/package.json")
update_package_lock("client/package-lock.json")
update_cargo_toml("android/native/Cargo.toml", "package", allow_workspace=False)
old_code, new_code = update_android_gradle("android/app/build.gradle.kts")
update_cargo_toml("web/Cargo.toml", "package", allow_workspace=False)

old_ver_display = ", ".join(sorted(old_versions))
print(f"Version: {old_ver_display} -> {new_version}")
print(f"Android versionCode: {old_code} -> {new_code}")
print("Updated manifests:")
for item in updated_files:
    print(f"  - {item}")
if skipped_workspace_files:
    print("Inherited from [workspace.package]:")
    for item in skipped_workspace_files:
        print(f"  - {item}")
PY
)"

printf '%s\n' "$SUMMARY"

LOCK_DIRS=(
  "."
  "client/src-tauri"
  "android/native"
  "web"
)

echo "Refreshing Cargo lockfiles:"
for rel_dir in "${LOCK_DIRS[@]}"; do
  lock_path="$REPO_ROOT/$rel_dir/Cargo.lock"
  if [[ ! -f "$lock_path" ]]; then
    continue
  fi

  label="${rel_dir}/Cargo.lock"
  label="${label#./}"

  if (cd "$REPO_ROOT/$rel_dir" && cargo update --workspace --offline >/dev/null 2>&1); then
    echo "  - $label (offline)"
  else
    echo "  - $label (retrying online index lookup for workspace-only update)..." >&2
    (cd "$REPO_ROOT/$rel_dir" && cargo update --workspace >/dev/null)
    echo "  - $label"
  fi
done

# Prune previous version hashes of first-party Airhand crates while keeping all third-party
# dependencies warm so repeated version bumps do not accumulate tens of GB in target/debug.
if [[ -d "$REPO_ROOT/client/src-tauri/target" ]]; then
  (cd "$REPO_ROOT/client/src-tauri" && cargo clean -p airhand -p airhand-proto -p airhand-link >/dev/null 2>&1 || true)
fi
if [[ -d "$REPO_ROOT/target" ]]; then
  (cd "$REPO_ROOT" && cargo clean -p airhand-proto -p airhand-link -p airhand-server >/dev/null 2>&1 || true)
fi

echo ""
echo "Done. Review changes with 'git diff' before committing and tagging v${NEW_VERSION}."
