#!/usr/bin/env bash
set -euo pipefail

PUBLIC_BASE_URL="${PUBLIC_BASE_URL:-https://aliyun-oss.yaklang.com/ytray}"
MAX_ATTEMPTS="${CDN_VERIFY_ATTEMPTS:-24}"
RETRY_DELAY_SECONDS="${CDN_VERIFY_DELAY_SECONDS:-10}"
VERSION_RE='^[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z][0-9A-Za-z.-]*)?$'
# Every supported platform ships exactly two release assets.
SUPPORTED_PLATFORMS="darwin windows linux"
ASSETS_PER_PLATFORM=2
# The default expectation is the historic one: darwin and windows only.
EXPECTED_PLATFORMS="${EXPECTED_PLATFORMS:-darwin windows}"

die() { echo "ERROR: $*" >&2; exit 1; }

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

file_size() {
  stat -c %s "$1" 2>/dev/null || stat -f %z "$1"
}

download_exact() {
  local url="$1" expected_file="$2" label="$3"
  local expected_hash output actual_hash attempt request_url
  expected_hash="$(sha256_file "$expected_file")"
  output="$WORK_DIR/download"
  for attempt in $(seq 1 "$MAX_ATTEMPTS"); do
    request_url="${url}?ci_verify=${CACHE_BUSTER}-${attempt}"
    if curl --compressed --retry 3 --retry-all-errors --connect-timeout 15 --max-time 180 \
      -H 'Cache-Control: no-cache' -fsSL "$request_url" -o "$output"; then
      actual_hash="$(sha256_file "$output")"
      if [[ "$actual_hash" == "$expected_hash" ]]; then
        echo "CDN verified: $label ($actual_hash)"
        return 0
      fi
      echo "CDN content mismatch for $label on attempt $attempt" >&2
    else
      echo "CDN download failed for $label on attempt $attempt" >&2
    fi
    if [[ "$attempt" -lt "$MAX_ATTEMPTS" ]]; then sleep "$RETRY_DELAY_SECONDS"; fi
  done
  die "CDN did not serve expected content: $url"
}

download_raw_exact() {
  local url="$1" expected_file="$2" label="$3"
  local expected_hash output headers actual_hash content_encoding attempt request_url
  expected_hash="$(sha256_file "$expected_file")"
  output="$WORK_DIR/raw-download"
  headers="$WORK_DIR/raw-headers"
  for attempt in $(seq 1 "$MAX_ATTEMPTS"); do
    request_url="${url}?ci_raw_verify=${CACHE_BUSTER}-${attempt}"
    if curl --retry 3 --retry-all-errors --connect-timeout 15 --max-time 180 \
      -H 'Accept-Encoding: identity' -H 'Cache-Control: no-cache' \
      -D "$headers" -fsSL "$request_url" -o "$output"; then
      actual_hash="$(sha256_file "$output")"
      if [[ "$actual_hash" == "$expected_hash" ]]; then
        echo "CDN raw-response verified: $label ($actual_hash)"
        return 0
      fi
      content_encoding="$(awk 'BEGIN { IGNORECASE=1 } /^content-encoding:/ { gsub("\\r", ""); value=$0 } END { print value }' "$headers")"
      echo "CDN raw-response mismatch for $label on attempt $attempt${content_encoding:+ ($content_encoding)}" >&2
    else
      echo "CDN raw-response download failed for $label on attempt $attempt" >&2
    fi
    if [[ "$attempt" -lt "$MAX_ATTEMPTS" ]]; then sleep "$RETRY_DELAY_SECONDS"; fi
  done
  die "CDN transformed raw response bytes; legacy clients cannot read: $url"
}

# parse_expected_platforms <raw> <array-name>
# Fills <array-name> with the platforms listed in <raw>. Spaces and commas are
# both accepted as separators. An unsupported or duplicated platform name is
# fatal so that a typo never silently shrinks the checked asset set.
parse_expected_platforms() {
  local raw="$1"
  local -n parsed="$2"
  local token existing duplicated
  local -a collected=()
  raw="${raw//,/ }"
  for token in $raw; do
    case " $SUPPORTED_PLATFORMS " in
      *" $token "*) ;;
      *) die "unsupported platform in EXPECTED_PLATFORMS: $token" ;;
    esac
    duplicated=0
    for existing in "${collected[@]}"; do
      if [[ "$existing" == "$token" ]]; then duplicated=1; break; fi
    done
    if [[ "$duplicated" -eq 1 ]]; then
      die "duplicate platform in EXPECTED_PLATFORMS: $token"
    fi
    collected+=("$token")
  done
  if [[ "${#collected[@]}" -eq 0 ]]; then
    die "EXPECTED_PLATFORMS must name at least one platform"
  fi
  parsed=("${collected[@]}")
}

# manifest_platform_diff <manifest> <expected-platforms>
# Prints how the platform set of the manifest differs from the expected one.
manifest_platform_diff() {
  local manifest="$1" expected_platforms="$2"
  local -a expected=() actual=() missing=() unexpected=()
  local token existing found without_platform summary part
  read -r -a expected <<< "$expected_platforms" || true
  mapfile -t actual < <(jq -r '.assets[] | .platform // empty' "$manifest" | sort -u)
  for token in "${expected[@]}"; do
    found=0
    for existing in "${actual[@]}"; do
      if [[ "$existing" == "$token" ]]; then found=1; break; fi
    done
    if [[ "$found" -eq 0 ]]; then missing+=("$token"); fi
  done
  for token in "${actual[@]}"; do
    found=0
    for existing in "${expected[@]}"; do
      if [[ "$existing" == "$token" ]]; then found=1; break; fi
    done
    if [[ "$found" -eq 0 ]]; then unexpected+=("$token"); fi
  done
  without_platform="$(jq '[.assets[] | select((.platform // "") == "")] | length' "$manifest")"
  summary=""
  if [[ "${#missing[@]}" -gt 0 ]]; then summary="missing platform(s): ${missing[*]}"; fi
  if [[ "${#unexpected[@]}" -gt 0 ]]; then
    part="unexpected platform(s): ${unexpected[*]}"
    if [[ -n "$summary" ]]; then summary="$summary; $part"; else summary="$part"; fi
  fi
  if [[ "$without_platform" != "0" ]]; then
    part="assets without a platform field: $without_platform"
    if [[ -n "$summary" ]]; then summary="$summary; $part"; else summary="$part"; fi
  fi
  if [[ -z "$summary" ]]; then summary="the platform set matches"; fi
  printf '%s\n' "$summary"
}

# verify_manifest_platforms <manifest> <expected-count> <expected-platforms>
# The asset count has to match the expected one and the platform set of the
# manifest has to match the expected platform set exactly.
verify_manifest_platforms() {
  local manifest="$1" expected_count="$2" expected_platforms="$3"
  local actual_count diff
  actual_count="$(jq -r '.assets | length' "$manifest")"
  diff="$(manifest_platform_diff "$manifest" "$expected_platforms")"
  if [[ "$actual_count" != "$expected_count" ]]; then
    die "manifest asset count mismatch: expected $expected_count assets for platforms [$expected_platforms], got $actual_count ($diff)"
  fi
  if [[ "$diff" != "the platform set matches" ]]; then
    die "manifest platform set mismatch: $diff"
  fi
}

# verify_release_manifest <manifest> <version>
# The expected platforms come from EXPECTED_PLATFORMS, whose default keeps the
# historic behaviour: darwin and windows, four assets.
verify_release_manifest() {
  local manifest="$1" version="$2"
  local raw="${EXPECTED_PLATFORMS:-darwin windows}"
  local -a platforms=()
  local platform_count expected_count expected_platforms actual_version
  parse_expected_platforms "$raw" platforms
  platform_count="${#platforms[@]}"
  expected_count=$(( ASSETS_PER_PLATFORM * platform_count ))
  expected_platforms="${platforms[*]}"
  actual_version="$(jq -r '.version // ""' "$manifest")"
  if [[ "$actual_version" != "$version" ]]; then
    die "manifest version mismatch: expected $version, got ${actual_version:-<empty>}"
  fi
  verify_manifest_platforms "$manifest" "$expected_count" "$expected_platforms"
}

main() {
  [[ "$VERSION" =~ $VERSION_RE ]] || die "invalid version: $VERSION"
  [[ -d "$DIST_DIR" ]] || die "dist directory is missing: $DIST_DIR"
  [[ -d "$INDEX_DIR" ]] || die "index directory is missing: $INDEX_DIR"
  MANIFEST="$DIST_DIR/manifest.json"
  [[ -s "$MANIFEST" ]] || die "manifest is missing: $MANIFEST"
  verify_release_manifest "$MANIFEST" "$VERSION"

  WORK_DIR="$(mktemp -d)"
  trap 'rm -rf "$WORK_DIR"' EXIT

  if [[ "$MODE" != feeds ]]; then
    download_exact "$PUBLIC_BASE_URL/$VERSION/manifest.json" "$MANIFEST" "version manifest"
    download_exact "$PUBLIC_BASE_URL/$VERSION/SHA256SUMS" "$DIST_DIR/SHA256SUMS" "SHA256SUMS"

    while IFS=$'\t' read -r filename expected_hash expected_size; do
      local_file="$DIST_DIR/$filename"
      checksum_file="$local_file.sha256.txt"
      [[ -s "$local_file" ]] || die "local release artifact is missing: $local_file"
      [[ -s "$checksum_file" ]] || die "local checksum is missing: $checksum_file"
      [[ "$(sha256_file "$local_file")" == "$expected_hash" ]] || die "local artifact hash mismatch: $filename"
      [[ "$(file_size "$local_file")" == "$expected_size" ]] || die "local artifact size mismatch: $filename"
      [[ "$(cut -d' ' -f1 "$checksum_file")" == "$expected_hash" ]] || die "checksum sidecar mismatch: $filename"
      download_exact "$PUBLIC_BASE_URL/$VERSION/$filename" "$local_file" "$filename"
      download_exact "$PUBLIC_BASE_URL/$VERSION/$filename.sha256.txt" "$checksum_file" "$filename.sha256.txt"
    done < <(jq -r '.assets[] | [.filename, .sha256, (.size | tostring)] | @tsv' "$MANIFEST")

    for feed in "$DIST_DIR"/appcast-*.xml; do
      download_exact "$PUBLIC_BASE_URL/$VERSION/$(basename "$feed")" "$feed" "immutable $(basename "$feed")"
    done
  fi
  [[ "$MODE" != immutable ]] || exit 0
  for feed in "$DIST_DIR"/appcast-*.xml; do
    download_exact "$PUBLIC_BASE_URL/$(basename "$feed")" "$feed" "$(basename "$feed")"
  done
  [[ "$MODE" != feeds ]] || exit 0

  download_raw_exact "$PUBLIC_BASE_URL/latest.json" "$INDEX_DIR/latest.json" "latest.json"
  download_exact "$PUBLIC_BASE_URL/latest.txt" "$INDEX_DIR/latest.txt" "latest.txt"
  download_exact "$PUBLIC_BASE_URL/latest-version.txt" "$INDEX_DIR/latest-version.txt" "latest-version.txt"
  download_raw_exact "$PUBLIC_BASE_URL/releases.json" "$INDEX_DIR/releases.json" "releases.json"

  echo "Aliyun CDN release verification passed for YTray $VERSION"
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  VERSION="${1:?usage: verify-release-cdn.sh <version> <dist-dir> <index-dir>}"
  DIST_DIR="${2:?usage: verify-release-cdn.sh <version> <dist-dir> <index-dir>}"
  INDEX_DIR="${3:?usage: verify-release-cdn.sh <version> <dist-dir> <index-dir>}"
  MODE="${4:-all}"
  CACHE_BUSTER="${GITHUB_RUN_ID:-manual}-${GITHUB_RUN_ATTEMPT:-0}-$VERSION"
  main
fi
