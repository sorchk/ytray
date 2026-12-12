#!/usr/bin/env bash
# Self check for the release manifest validation of script/verify-release-cdn.sh.
#
# The real script downloads every release file from the CDN, so this test never
# runs the full flow. It only calls the manifest validation helpers that
# script/verify-release-cdn.sh exposes when it is sourced, which keeps the
# command line contract of the script untouched.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERIFY_SCRIPT="$ROOT/script/verify-release-cdn.sh"
VERSION="1.2.3"
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT
mkdir -p "$WORK_DIR/payloads"

failures=0
checks=0

report_ok() {
  checks=$((checks + 1))
  printf 'ok %d - %s\n' "$checks" "$1"
}

report_not_ok() {
  checks=$((checks + 1))
  failures=$((failures + 1))
  printf 'not ok %d - %s\n' "$checks" "$1" >&2
}

file_size() {
  stat -c %s "$1" 2>/dev/null || stat -f %z "$1"
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

# asset_json <platform> <architecture> <kind> <filename>
asset_json() {
  local platform="$1" architecture="$2" kind="$3" filename="$4"
  local file="$WORK_DIR/payloads/$filename"
  printf 'payload for %s\n' "$filename" > "$file"
  jq -n --arg platform "$platform" --arg architecture "$architecture" --arg kind "$kind" \
    --arg filename "$filename" --arg sha256 "$(sha256_of "$file")" \
    --argjson size "$(file_size "$file")" \
    '{platform:$platform, architecture:$architecture, kind:$kind, filename:$filename, sha256:$sha256, size:$size}'
}

# build_manifest <output> <version> <platform>...
build_manifest() {
  local output="$1" version="$2"
  shift 2
  local platform
  {
    for platform in "$@"; do
      case "$platform" in
        darwin)
          asset_json darwin arm64 dmg "YTray-$version-darwin-arm64.dmg"
          asset_json darwin amd64 dmg "YTray-$version-darwin-amd64.dmg"
          ;;
        windows)
          asset_json windows amd64 setup "YTray-$version-windows-amd64-setup.exe"
          asset_json windows 386 setup "YTray-$version-windows-386-setup.exe"
          ;;
        linux)
          asset_json linux amd64 appimage "YTray-$version-linux-amd64.AppImage"
          asset_json linux amd64 deb "YTray-$version-linux-amd64.deb"
          ;;
        solaris)
          asset_json solaris amd64 appimage "YTray-$version-solaris-amd64.AppImage"
          asset_json solaris amd64 deb "YTray-$version-solaris-amd64.deb"
          ;;
        *)
          echo "unknown test platform: $platform" >&2
          return 1
          ;;
      esac
    done
  } | jq -s --arg version "$version" \
    '{schema_version:1, product:"ytray", version:$version, assets:.}' > "$output"
}

# build_mixed_manifest <output> <version> <platform>:<count>...
# Builds a manifest whose assets are not distributed two per platform, so the
# asset count and the platform set can be checked independently.
build_mixed_manifest() {
  local output="$1" version="$2"
  shift 2
  local spec platform count index
  {
    for spec in "$@"; do
      platform="${spec%%:*}"
      count="${spec##*:}"
      for ((index = 0; index < count; index++)); do
        asset_json "$platform" "arch$index" "kind$index" "YTray-$version-$platform-$index.bin"
      done
    done
  } | jq -s --arg version "$version" \
    '{schema_version:1, product:"ytray", version:$version, assets:.}' > "$output"
}

# run_verify <manifest> [platforms]
# Prints the combined output of the manifest validation and returns its exit code.
# "platforms" is a space or comma separated list; the literal UNSET means that
# EXPECTED_PLATFORMS is not exported at all.
run_verify() {
  local manifest="$1" platforms="${2:-UNSET}"
  (
    if [[ "$platforms" == "UNSET" ]]; then
      unset EXPECTED_PLATFORMS
    else
      export EXPECTED_PLATFORMS="$platforms"
    fi
    source "$VERIFY_SCRIPT"
    if ! declare -F verify_release_manifest >/dev/null; then
      echo "verify_release_manifest is not defined by $VERIFY_SCRIPT" >&2
      exit 127
    fi
    verify_release_manifest "$manifest" "$VERSION"
  ) 2>&1
}

expect_pass() {
  local name="$1" manifest="$2" platforms="${3:-UNSET}" output status=0
  output="$(run_verify "$manifest" "$platforms")" || status=$?
  if [[ "$status" -eq 0 ]]; then
    report_ok "$name"
  else
    report_not_ok "$name (expected success, got exit $status: $output)"
  fi
}

expect_fail() {
  local name="$1" manifest="$2" platforms="${3:-UNSET}" needle="${4:-}" output status=0
  output="$(run_verify "$manifest" "$platforms")" || status=$?
  # The script path itself contains "linux", so it is removed before the error
  # message is matched against the expected needle.
  output="${output//"$VERIFY_SCRIPT"/<script>}"
  if [[ "$status" -eq 0 ]]; then
    report_not_ok "$name (expected failure, got success)"
    return
  fi
  if [[ "$output" != *"ERROR:"* ]]; then
    report_not_ok "$name (expected a validation error, got: $output)"
    return
  fi
  if [[ -n "$needle" ]] && [[ "$output" != *"$needle"* ]]; then
    report_not_ok "$name (expected the error to mention '$needle', got: $output)"
    return
  fi
  report_ok "$name"
}

MANIFEST_ALL="$WORK_DIR/manifest-all.json"
MANIFEST_NO_LINUX="$WORK_DIR/manifest-no-linux.json"
MANIFEST_DARWIN="$WORK_DIR/manifest-darwin.json"
MANIFEST_FOREIGN="$WORK_DIR/manifest-foreign.json"
MANIFEST_MIXED="$WORK_DIR/manifest-mixed.json"
build_manifest "$MANIFEST_ALL" "$VERSION" darwin windows linux
build_manifest "$MANIFEST_NO_LINUX" "$VERSION" darwin windows
build_manifest "$MANIFEST_DARWIN" "$VERSION" darwin
build_manifest "$MANIFEST_FOREIGN" "$VERSION" darwin windows solaris
build_mixed_manifest "$MANIFEST_MIXED" "$VERSION" darwin:2 windows:1 solaris:1

# 1. The linux assets are accepted when EXPECTED_PLATFORMS asks for them.
expect_pass "6 assets (darwin windows linux) pass with EXPECTED_PLATFORMS='darwin windows linux'" \
  "$MANIFEST_ALL" "darwin windows linux"

# 2. The default expectation still rejects a manifest that carries linux assets.
expect_fail "6 assets fail with EXPECTED_PLATFORMS unset" "$MANIFEST_ALL" UNSET "asset count"

# 3. A missing linux asset is reported when linux is expected.
expect_fail "4 assets fail with EXPECTED_PLATFORMS='darwin windows linux'" \
  "$MANIFEST_NO_LINUX" "darwin windows linux" "linux"

# 4. A manifest that carries linux assets fails when linux is not expected.
expect_fail "6 assets fail with EXPECTED_PLATFORMS='darwin windows'" \
  "$MANIFEST_ALL" "darwin windows" "linux"

# 5. An unsupported platform name is rejected with a clear error.
expect_fail "EXPECTED_PLATFORMS='darwin windows solaris' fails" \
  "$MANIFEST_ALL" "darwin windows solaris" "solaris"

# 6. The default behaviour is unchanged: a 4 asset manifest still passes.
expect_pass "4 assets pass with EXPECTED_PLATFORMS unset" "$MANIFEST_NO_LINUX" UNSET

# 7. Only the requested platform is required.
expect_pass "darwin only manifest passes with EXPECTED_PLATFORMS='darwin'" \
  "$MANIFEST_DARWIN" "darwin"

# 8. The platform set has to match exactly, a missing platform is an error too.
expect_fail "4 assets fail with EXPECTED_PLATFORMS='darwin'" \
  "$MANIFEST_NO_LINUX" "darwin" "windows"

# 9. The command line contract of the script is untouched.
cli_status=0
cli_output="$(bash "$VERIFY_SCRIPT" 2>&1)" || cli_status=$?
if [[ "$cli_status" -ne 0 && "$cli_output" == *"usage: verify-release-cdn.sh"* ]]; then
  report_ok "the script still refuses to run without its arguments"
else
  report_not_ok "the script still refuses to run without its arguments (exit $cli_status: $cli_output)"
fi

# 10. The asset count alone is not enough: the platform set has to match exactly,
#     even when the number of assets is the expected one.
expect_fail "6 assets with an unexpected platform fail with EXPECTED_PLATFORMS='darwin windows linux'" \
  "$MANIFEST_FOREIGN" "darwin windows linux" "solaris"

# 11. A manifest with the expected asset count but a foreign platform fails too.
expect_fail "4 assets with a foreign platform fail with EXPECTED_PLATFORMS='darwin windows'" \
  "$MANIFEST_MIXED" "darwin windows" "solaris"

# 12. A comma separated platform list behaves like a space separated one:
#     both spellings have to be accepted and both have to succeed.
comma_status=0
space_status=0
comma_output="$(run_verify "$MANIFEST_ALL" "darwin,windows,linux")" || comma_status=$?
space_output="$(run_verify "$MANIFEST_ALL" "darwin windows linux")" || space_status=$?
if [[ "$comma_status" -eq 0 && "$space_status" -eq 0 ]]; then
  report_ok "comma separated EXPECTED_PLATFORMS='darwin,windows,linux' behaves like 'darwin windows linux'"
else
  report_not_ok "comma separated EXPECTED_PLATFORMS='darwin,windows,linux' behaves like 'darwin windows linux' (comma exit $comma_status: $comma_output; space exit $space_status: $space_output)"
fi

# 13. A duplicated platform name is rejected with a clear error.
expect_fail "EXPECTED_PLATFORMS='darwin darwin linux' fails" \
  "$MANIFEST_ALL" "darwin darwin linux" "duplicate platform in EXPECTED_PLATFORMS: darwin"

if [[ "$failures" -eq 0 ]]; then
  echo "verify-release-cdn manifest checks passed ($checks checks)"
  exit 0
fi
echo "verify-release-cdn manifest checks failed ($failures of $checks checks)" >&2
exit 1
