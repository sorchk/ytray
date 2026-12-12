#!/usr/bin/env bash
set -euo pipefail

VERSION="${1:?usage: prepare-release-index.sh <version> <manifest.json> [output-dir]}"
MANIFEST="${2:?usage: prepare-release-index.sh <version> <manifest.json> [output-dir]}"
OUT_DIR="${3:-release-index}"
PUBLIC_BASE_URL="${PUBLIC_BASE_URL:-https://aliyun-oss.yaklang.com/ytray}"
RELEASES_URL="${RELEASES_URL:-${PUBLIC_BASE_URL}/releases.json}"
VERSION_RE='^[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z][0-9A-Za-z.-]*)?$'

die() { echo "ERROR: $*" >&2; exit 1; }

[[ "$VERSION" =~ $VERSION_RE ]] || die "invalid version: $VERSION"
[[ -s "$MANIFEST" ]] || die "manifest is missing: $MANIFEST"
jq -e --arg version "$VERSION" '
  .schema_version == 1 and .product == "ytray" and .version == $version and
  (.plugin.version | type == "string" and length > 0)
' "$MANIFEST" >/dev/null ||
  die "manifest schema validation failed: schema_version, product, version or plugin.version is invalid"

jq -e '.assets | type == "array"' "$MANIFEST" >/dev/null ||
  die "manifest schema validation failed: assets must be an array"

# The asset count is relaxed from "exactly four" to "at least five", every
# further asset only has to stay inside the whitelists below.
asset_count="$(jq -r '.assets | length' "$MANIFEST")"
[[ "$asset_count" -ge 5 ]] ||
  die "manifest schema validation failed: expected at least 5 assets, found $asset_count"

# The platform, kind and architecture whitelists. The linux platform only ships
# the amd64 build, so linux:arm64 and friends are rejected here.
unsupported_assets="$(jq -r '
  [.assets[]
    | select(
        (.platform != "darwin" and .platform != "windows" and .platform != "linux") or
        (.kind != "dmg" and .kind != "setup" and .kind != "appimage" and .kind != "deb") or
        (.architecture != "arm64" and .architecture != "amd64" and .architecture != "386") or
        (.platform == "linux" and .architecture != "amd64")
      )
    | (.platform // "?") + ":" + (.architecture // "?") + ":" + (.kind // "?")]
  | join(", ")
' "$MANIFEST")" || die "manifest schema validation failed: the manifest is not a valid asset list"
[[ -z "$unsupported_assets" ]] ||
  die "manifest schema validation failed: unsupported assets: $unsupported_assets"

# The assets every release has to ship.
missing_assets="$(jq -r --argjson required '[
  "darwin:amd64:dmg",
  "darwin:arm64:dmg",
  "windows:386:setup",
  "windows:amd64:setup",
  "linux:amd64:appimage"
]' '
  $required - [.assets[] | .platform + ":" + .architecture + ":" + .kind] | join(", ")
' "$MANIFEST")" || die "manifest schema validation failed: the manifest is not a valid asset list"
[[ -z "$missing_assets" ]] ||
  die "manifest schema validation failed: missing required assets: $missing_assets"

# The per asset invariants, unchanged, reported with the offending assets.
reject_assets() {
  local condition="$1" reason="$2" offenders=""
  if ! jq -e --arg base "$PUBLIC_BASE_URL/$VERSION/" "all(.assets[]; ($condition))" "$MANIFEST" >/dev/null 2>&1; then
    offenders="$(jq -r --arg base "$PUBLIC_BASE_URL/$VERSION/" \
      "[.assets[] | select(($condition) | not) | (.platform // \"?\") + \":\" + (.architecture // \"?\") + \":\" + (.kind // \"?\")] | join(\", \")" \
      "$MANIFEST" 2>/dev/null || true)"
    die "manifest schema validation failed: $reason${offenders:+ (offending assets: $offenders)}"
  fi
}

reject_assets '(.filename | type == "string" and test("^[^/\\\\]+$"))' 'filename must be a path segment without / or \\'
reject_assets '(.url | startswith($base))' "url must start with $PUBLIC_BASE_URL/$VERSION/"
reject_assets '(.sha256 | test("^[a-f0-9]{64}$"))' 'sha256 must match ^[a-f0-9]{64}$'
reject_assets '(.size | type == "number" and . > 0)' 'size must be a number greater than 0'

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

if [[ -n "${EXISTING_RELEASES_FILE:-}" ]]; then
  cp "$EXISTING_RELEASES_FILE" "$OUT_DIR/releases.previous.json"
else
  status="$(curl --compressed --retry 3 --retry-all-errors -sS -L -o "$OUT_DIR/releases.previous.json" -w '%{http_code}' "$RELEASES_URL")" ||
    die "failed to fetch existing release index"
  case "$status" in
    200) ;;
    404) printf '%s\n' '{"schema_version":1,"product":"ytray","latest":"","versions":[]}' > "$OUT_DIR/releases.previous.json" ;;
    *) die "unexpected HTTP $status while fetching release index" ;;
  esac
fi

jq -e '.schema_version == 1 and .product == "ytray" and (.versions | type == "array")' \
  "$OUT_DIR/releases.previous.json" >/dev/null || die "existing releases index is invalid"

python3 - "$OUT_DIR/releases.previous.json" "$MANIFEST" "$VERSION" <<'PYVALIDATE'
import json, sys
previous, manifest = (json.load(open(path)) for path in sys.argv[1:3])
def parts(value):
    return tuple(map(int, value.split('.')))
latest = previous.get('latest', '')
if latest and parts(latest) > parts(sys.argv[3]):
    raise SystemExit('Refusing to downgrade the published latest version')
for entry in previous['versions']:
    if entry.get('version') == sys.argv[3] and entry != manifest:
        raise SystemExit('Refusing to overwrite a different immutable release')
PYVALIDATE

jq --slurpfile release "$MANIFEST" --arg version "$VERSION" '
  .latest = $version |
  .versions = ([$release[0]] + [.versions[] | select(.version != $version)])
' "$OUT_DIR/releases.previous.json" > "$OUT_DIR/releases.json"

cp "$MANIFEST" "$OUT_DIR/latest.json"
printf '%s\n' "$VERSION" > "$OUT_DIR/latest.txt"
printf '%s\n' "$VERSION" > "$OUT_DIR/latest-version.txt"
jq -e --arg version "$VERSION" '.latest == $version and .versions[0].version == $version' \
  "$OUT_DIR/releases.json" >/dev/null

echo "Prepared YTray release index for $VERSION"
