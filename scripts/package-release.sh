#!/usr/bin/env bash
set -euo pipefail

script_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
repo_root="$script_root"

fail() {
  printf 'release packaging failed: %s\n' "$1" >&2
  exit 1
}

read_package_version() {
  local manifest="$1/Cargo.toml"
  [[ -f "$manifest" ]] || fail "Cargo.toml is missing from the repository root"
  python3 - "$manifest" <<'PY'
import pathlib
import sys
import tomllib

manifest = tomllib.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))
package = manifest.get("package", {})
if package.get("name") != "lbx-timer" or not isinstance(package.get("version"), str):
    raise SystemExit("Cargo.toml does not describe the lbx-timer package")
print(package["version"])
PY
}

check_tag_version() {
  local tag="$1"
  local root="$2"
  local version
  version="$(read_package_version "$root")"
  [[ "$tag" == "v$version" ]] || fail "tag $tag does not match Cargo version v$version"
}

if [[ "${1:-}" == "--check-version" ]]; then
  [[ $# -ge 2 && $# -le 3 ]] || fail "usage: package-release.sh --check-version TAG [REPOSITORY_ROOT]"
  tag="$2"
  repo_root="${3:-$script_root}"
  check_tag_version "$tag" "$repo_root"
  printf 'tag %s matches Cargo.toml\n' "$tag"
  exit 0
fi

[[ $# -ge 3 && $# -le 4 ]] || fail "usage: package-release.sh TAG PLATFORM OUTPUT_DIR [REPOSITORY_ROOT]"
tag="$1"
platform="$2"
output_dir="$3"
repo_root="${4:-$script_root}"
check_tag_version "$tag" "$repo_root"

case "$platform" in
  linux-x86_64)
    expected_os="Linux"
    expected_machine="x86_64"
    binary_kind="elf-x86_64"
    ;;
  macos-arm64)
    expected_os="Darwin"
    expected_machine="arm64"
    binary_kind="macho-arm64"
    ;;
  macos-x86_64)
    expected_os="Darwin"
    expected_machine="x86_64"
    binary_kind="macho-x86_64"
    ;;
  *)
    fail "unsupported release platform $platform"
    ;;
esac

actual_os="$(uname -s)"
actual_machine="$(uname -m)"
if [[ "$actual_os" != "$expected_os" || "$actual_machine" != "$expected_machine" ]]; then
  fail "$platform does not match this runner ($actual_os/$actual_machine)"
fi

binary="$repo_root/target/release/lbx-timer"
[[ -x "$binary" ]] || fail "release binary is missing or not executable"
command -v file >/dev/null 2>&1 || fail "the file utility is required to verify release architecture"
description="$(file -b "$binary")"
case "$binary_kind" in
  elf-x86_64)
    [[ "$description" == *ELF* && ( "$description" == *x86-64* || "$description" == *x86_64* ) ]] \
      || fail "release binary architecture does not match linux-x86_64"
    ;;
  macho-arm64)
    [[ "$description" == *Mach-O* && "$description" == *arm64* ]] \
      || fail "release binary architecture does not match macos-arm64"
    ;;
  macho-x86_64)
    [[ "$description" == *Mach-O* && "$description" == *x86_64* ]] \
      || fail "release binary architecture does not match macos-x86_64"
    ;;
esac

stage_dir="$(mktemp -d "${TMPDIR:-/tmp}/lbx-release-package.XXXXXX")"
trap 'rm -rf "$stage_dir"' EXIT HUP INT TERM
mkdir -p "$stage_dir/content" "$stage_dir/output"
install -m 0755 "$binary" "$stage_dir/content/lbx-timer"
package_files=(lbx-timer)
for name in README.md LICENSE; do
  if [[ -f "$repo_root/$name" ]]; then
    cp "$repo_root/$name" "$stage_dir/content/$name"
    package_files+=("$name")
  fi
done

archive_name="lbx-timer-${tag}-${platform}.tar.gz"
COPYFILE_DISABLE=1 tar -czf "$stage_dir/output/$archive_name" -C "$stage_dir/content" "${package_files[@]}"
(
  cd "$stage_dir/output"
  shasum -a 256 "$archive_name" > SHA256SUMS
)

if [[ "$output_dir" != /* ]]; then
  output_dir="$repo_root/$output_dir"
fi
mkdir -p "$output_dir"
mv -f "$stage_dir/output/$archive_name" "$output_dir/$archive_name"
mv -f "$stage_dir/output/SHA256SUMS" "$output_dir/SHA256SUMS"
printf 'created %s and SHA256SUMS\n' "$output_dir/$archive_name"
