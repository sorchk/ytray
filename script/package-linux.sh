#!/usr/bin/env bash
# Turn the Tauri bundle of the Linux shell into the release asset names.
#
# Tauri names the files it builds after the product, the version and the
# architecture (`YTray_0.3.6_amd64.AppImage`), but the release protocol asks
# for `YTray-<version>-linux-amd64.AppImage` and `YTray-<version>-linux-amd64.deb`.
# The release script looks the assets up by those names, so the bundle is
# renamed here.
set -euo pipefail

BUNDLE_DIR=""
OUT_DIR=""
VERSION=""
ARCH="amd64"

usage() {
    cat <<'EOF'
Usage: script/package-linux.sh --bundle-dir <dir> --version <version> --arch amd64 --out-dir <dir>

Rename the Linux bundle produced by Tauri into the release asset names.

Options:
  --bundle-dir <dir>   directory that holds the Tauri bundle (linux/src-tauri/target/release/bundle)
  --version <version>  release version of the assets, for example 0.3.6
  --arch <arch>        target architecture, only amd64 is published today
  --out-dir <dir>      directory the renamed assets are written to
  -h, --help           show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --bundle-dir) BUNDLE_DIR="${2:?--bundle-dir requires a directory}"; shift 2 ;;
        --out-dir) OUT_DIR="${2:?--out-dir requires a directory}"; shift 2 ;;
        --version) VERSION="${2:?--version requires a version}"; shift 2 ;;
        --arch) ARCH="${2:?--arch requires an architecture}"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "Unknown option: $1" >&2; usage >&2; exit 1 ;;
    esac
done

if [[ -z "$BUNDLE_DIR" || -z "$OUT_DIR" || -z "$VERSION" ]]; then
    echo "--bundle-dir, --version and --out-dir are required." >&2
    usage >&2
    exit 1
fi

[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z][0-9A-Za-z.-]*)?$ ]] || {
    echo "Invalid version: $VERSION" >&2
    exit 1
}

# The version becomes part of a file name, so it must not be able to leave the
# output directory.
if [[ "$VERSION" == *"/"* || "$VERSION" == *".."* ]]; then
    echo "Invalid version: $VERSION" >&2
    exit 1
fi

if [[ "$ARCH" != "amd64" ]]; then
    echo "Unsupported --arch value: $ARCH (only amd64 is published today)" >&2
    exit 1
fi

[[ -d "$BUNDLE_DIR" ]] || {
    echo "The bundle directory does not exist: $BUNDLE_DIR" >&2
    exit 1
}

APPIMAGE_NAME="YTray-$VERSION-linux-$ARCH.AppImage"
DEB_NAME="YTray-$VERSION-linux-$ARCH.deb"

# The version of a Tauri bundle file is the release version inside its name.
# The name itself is not written down here: Tauri changes it with the
# product, the version and the architecture, so the files are looked up and
# the version is read out of the name that was found.
version_of() {
    local path="$1"
    local name="${path##*/}"
    local without_extension="${name%.*}"
    if [[ "$without_extension" =~ ([0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z][0-9A-Za-z.-]*)?) ]]; then
        printf '%s' "${BASH_REMATCH[1]}"
    fi
}

# Find the file of the bundle that carries the wanted version.
# Nothing is written when the file is missing or empty: an empty asset is
# worse than a failed release.
find_the_source() {
    local extension="$1"
    local found=""
    local other_versions=""
    local candidate=""
    local candidate_version=""

    while IFS= read -r candidate; do
        candidate_version="$(version_of "$candidate")"
        if [[ "$candidate_version" == "$VERSION" ]]; then
            if [[ -n "$found" ]]; then
                echo "The bundle holds more than one $extension for version $VERSION: $found and $candidate" >&2
                exit 1
            fi
            found="$candidate"
        elif [[ -n "$candidate_version" ]]; then
            other_versions="$other_versions $candidate_version"
        fi
    done < <(find "$BUNDLE_DIR" -type f -name "*.$extension" | sort)

    if [[ -z "$found" ]]; then
        if [[ -n "$other_versions" ]]; then
            echo "The bundle holds no $extension for version $VERSION (it holds:$other_versions)." >&2
        else
            echo "The bundle holds no $extension at all: $BUNDLE_DIR" >&2
        fi
        exit 1
    fi

    if [[ ! -s "$found" ]]; then
        echo "The bundled file is empty: $found" >&2
        exit 1
    fi

    printf '%s' "$found"
}

mkdir -p "$OUT_DIR"

APPIMAGE_SOURCE="$(find_the_source "AppImage")"
DEB_SOURCE="$(find_the_source "deb")"

cp "$APPIMAGE_SOURCE" "$OUT_DIR/$APPIMAGE_NAME"
cp "$DEB_SOURCE" "$OUT_DIR/$DEB_NAME"

for asset in "$OUT_DIR/$APPIMAGE_NAME" "$OUT_DIR/$DEB_NAME"; do
    if [[ ! -s "$asset" ]]; then
        echo "The copied asset is empty: $asset" >&2
        exit 1
    fi
done

# The app image is run by the user, so it has to be executable.
chmod +x "$OUT_DIR/$APPIMAGE_NAME"

echo "appimage=$OUT_DIR/$APPIMAGE_NAME"
echo "deb=$OUT_DIR/$DEB_NAME"
echo "version=$VERSION"
echo "architecture=$ARCH"
echo "source_appimage=$APPIMAGE_SOURCE"
echo "source_deb=$DEB_SOURCE"
