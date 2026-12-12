#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
VERSION="0.1.0"
BASE="https://aliyun-oss.yaklang.com/ytray/$VERSION"

# write_manifest <output-file> <assets-json-array>
# The asset urls are derived from $BASE and every sha256 is 64 hex characters.
write_manifest() {
  jq -n --arg base "$BASE" --argjson assets "$2" '{
    schema_version: 1, product: "ytray", version: "0.1.0", released_at: "2026-08-23T00:00:00Z",
    plugin: {name: "Yakit Browser Agent", version: "1.2.3"},
    assets: ($assets | map(.sha256 = (.sha * 64) | .url = ($base + "/" + .filename)))
  }' > "$1"
}

# expect_rejection <label> <manifest-file> <expected-message-fragment>
expect_rejection() {
  local label="$1" manifest="$2" expect="$3"
  if EXISTING_RELEASES_FILE="$WORK/existing.json" \
    bash "$ROOT/script/prepare-release-index.sh" "$VERSION" "$manifest" "$WORK/rejected" 2>"$WORK/rejected.err"; then
    echo "$label was incorrectly accepted" >&2; exit 1
  fi
  if ! grep -qF "$expect" "$WORK/rejected.err"; then
    echo "$label was rejected without mentioning '$expect':" >&2
    cat "$WORK/rejected.err" >&2
    exit 1
  fi
}

MACWIN_ITEMS='
  {"platform":"darwin","architecture":"arm64","kind":"dmg","filename":"a","sha":"a","size":101},
  {"platform":"darwin","architecture":"amd64","kind":"dmg","filename":"b","sha":"b","size":102},
  {"platform":"windows","architecture":"amd64","kind":"setup","filename":"c","sha":"c","size":103},
  {"platform":"windows","architecture":"386","kind":"setup","filename":"d","sha":"d","size":104}
'
MACWIN_ASSETS="[$MACWIN_ITEMS]"
LINUX_APPIMAGE='{"platform":"linux","architecture":"amd64","kind":"appimage","filename":"e","sha":"e","size":105}'
LINUX_DEB='{"platform":"linux","architecture":"amd64","kind":"deb","filename":"f","sha":"f","size":106}'
LINUX_ARM64_APPIMAGE='{"platform":"linux","architecture":"arm64","kind":"appimage","filename":"g","sha":"0","size":107}'
WINDOWS_MSI='{"platform":"windows","architecture":"amd64","kind":"msi","filename":"h","sha":"1","size":108}'
FREEBSD_TAR='{"platform":"freebsd","architecture":"amd64","kind":"tar","filename":"i","sha":"2","size":109}'

# ---------------------------------------------------------------------------
# A complete release: the four mac/windows assets plus the two linux ones.
# ---------------------------------------------------------------------------
write_manifest "$WORK/manifest.json" "[$MACWIN_ITEMS,$LINUX_APPIMAGE,$LINUX_DEB]"
printf '%s\n' '{"schema_version":1,"product":"ytray","latest":"0.0.9","versions":[]}' > "$WORK/existing.json"

EXISTING_RELEASES_FILE="$WORK/existing.json" \
  bash "$ROOT/script/prepare-release-index.sh" "$VERSION" "$WORK/manifest.json" "$WORK/out"
jq -e '.latest == "0.1.0" and .versions[0].version == "0.1.0"' "$WORK/out/releases.json" >/dev/null
test "$(tr -d '\r\n' < "$WORK/out/latest.txt")" = "$VERSION"
test "$(tr -d '\r\n' < "$WORK/out/latest-version.txt")" = "$VERSION"
cmp "$WORK/out/latest.txt" "$WORK/out/latest-version.txt"
cmp "$WORK/manifest.json" "$WORK/out/latest.json"
jq -e '.version == "0.1.0"' "$WORK/out/latest.json" >/dev/null
jq -e '[.assets[] | select(.platform=="linux")] | length == 2' "$WORK/out/latest.json" >/dev/null
jq -e '[.assets[] | select(.platform=="linux")] | map(.kind) | sort == ["appimage","deb"]' \
  "$WORK/out/latest.json" >/dev/null

cp "$WORK/out/releases.json" "$WORK/retry-existing.json"
EXISTING_RELEASES_FILE="$WORK/retry-existing.json" \
  bash "$ROOT/script/prepare-release-index.sh" "$VERSION" "$WORK/manifest.json" "$WORK/retry-out"
cmp "$WORK/out/releases.json" "$WORK/retry-out/releases.json"
cmp "$WORK/out/latest-version.txt" "$WORK/retry-out/latest-version.txt"
echo "release index test passed"

jq '.latest = "0.2.0"' "$WORK/existing.json" > "$WORK/newer.json"
if EXISTING_RELEASES_FILE="$WORK/newer.json" bash "$ROOT/script/prepare-release-index.sh" "$VERSION" "$WORK/manifest.json" "$WORK/downgrade" 2>"$WORK/downgrade.err"; then
  echo "Downgrade was incorrectly accepted" >&2; exit 1
fi
grep -q "downgrade" "$WORK/downgrade.err" || {
  echo "Downgrade was rejected for the wrong reason:" >&2; cat "$WORK/downgrade.err" >&2; exit 1; }
jq '.assets[0].size = 999' "$WORK/manifest.json" > "$WORK/conflict.json"
if EXISTING_RELEASES_FILE="$WORK/retry-existing.json" bash "$ROOT/script/prepare-release-index.sh" "$VERSION" "$WORK/conflict.json" "$WORK/conflict" 2>"$WORK/conflict.err"; then
  echo "Conflicting historical release was incorrectly accepted" >&2; exit 1
fi
grep -q "immutable" "$WORK/conflict.err" || {
  echo "Conflicting release was rejected for the wrong reason:" >&2; cat "$WORK/conflict.err" >&2; exit 1; }
echo "release downgrade and immutability checks passed"

# ---------------------------------------------------------------------------
# Linux assets.
# ---------------------------------------------------------------------------

# The total asset count is relaxed to ">= 5": a five asset release without the
# optional linux:amd64:deb is still accepted.
write_manifest "$WORK/five-assets.json" "[$MACWIN_ITEMS,$LINUX_APPIMAGE]"
EXISTING_RELEASES_FILE="$WORK/existing.json" \
  bash "$ROOT/script/prepare-release-index.sh" "$VERSION" "$WORK/five-assets.json" "$WORK/five-out"
jq -e '.version == "0.1.0"' "$WORK/five-out/latest.json" >/dev/null
echo "five asset release accepted"

# The mac/windows assets alone are not a complete release any more.
write_manifest "$WORK/macwin-only.json" "$MACWIN_ASSETS"
expect_rejection "A mac/windows only manifest" "$WORK/macwin-only.json" "expected at least 5 assets, found 4"

# linux:amd64:appimage is mandatory.
write_manifest "$WORK/missing-appimage.json" "[$MACWIN_ITEMS,$LINUX_DEB]"
expect_rejection "A manifest without linux:amd64:appimage" "$WORK/missing-appimage.json" "missing required assets: linux:amd64:appimage"

# The linux architecture is amd64 only.
write_manifest "$WORK/linux-arm64.json" \
  "[$MACWIN_ITEMS,$LINUX_APPIMAGE,$LINUX_ARM64_APPIMAGE,$LINUX_DEB]"
expect_rejection "A linux:arm64:appimage manifest" "$WORK/linux-arm64.json" "unsupported assets: linux:arm64:appimage"

# Unknown kinds and unknown platforms are rejected.
write_manifest "$WORK/unknown-kind.json" \
  "[$MACWIN_ITEMS,$LINUX_APPIMAGE,$WINDOWS_MSI]"
expect_rejection "A manifest with the unknown kind msi" "$WORK/unknown-kind.json" "unsupported assets: windows:amd64:msi"

write_manifest "$WORK/unknown-platform.json" \
  "[$MACWIN_ITEMS,$LINUX_APPIMAGE,$FREEBSD_TAR]"
expect_rejection "A manifest with the unknown platform freebsd" "$WORK/unknown-platform.json" "unsupported assets: freebsd:amd64:tar"

# The size of every asset must stay greater than zero.
write_manifest "$WORK/zero-size.json" "[$MACWIN_ITEMS,$LINUX_APPIMAGE,$LINUX_DEB]"
jq '.assets[4].size = 0' "$WORK/zero-size.json" > "$WORK/zero-size-out.json"
expect_rejection "A manifest with a zero sized asset" "$WORK/zero-size-out.json" "size must be a number greater than 0"

echo "release index linux asset checks passed"
