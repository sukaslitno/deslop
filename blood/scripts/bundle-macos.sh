#!/usr/bin/env bash
# Build, assemble, code-sign, and optionally package the native macOS Deslop.app bundle from Blood.
#
# Usage:
#   blood/scripts/bundle-macos.sh [OPTIONS]
#
# Options:
#   --out-dir <DIR>           Output directory for Deslop.app (and optional DMG/checksums).
#                             Default: <repo>/blood/dist
#   --version <VER>           CFBundleShortVersionString and DMG version tag (default: 0.2.0)
#   --build <BUILD>           CFBundleVersion (default: $DESLOP_BUILD or short git SHA)
#   --dmg                     Also create Deslop_<version>_<arch>.dmg and checksums.txt
#   --dmg-only                Implies --dmg; unregisters and deletes staging Deslop.app afterward
#   --sign-identity <ID>      codesign identity (default: "${SIGN_IDENTITY:--}" ad-hoc)
#   --db <DIR>                Custom Blood store DB directory passed as `blood --db <DIR>`
#   --frozen                  Pass `--frozen` to `blood` (offline/locked verification in CI)
#   --dev                     Build with `blood build --dev` instead of `--release`
#   -h, --help                Show this help and exit

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BLOOD_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd "$BLOOD_DIR/.." && pwd)"

LSR="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
PLIST_TEMPLATE="$BLOOD_DIR/bundle/macos/Info.plist.in"
ENTITLEMENTS="$BLOOD_DIR/bundle/macos/entitlements.plist"
ICON_SRC="$REPO_ROOT/app/src-tauri/icons/icon.icns"

OUT_DIR=""
VERSION="0.2.0"
BUILD="${DESLOP_BUILD:-}"
MAKE_DMG=0
DMG_ONLY=0
SIGN_IDENTITY="${SIGN_IDENTITY:--}"
BLOOD_DB="${BLOOD_DB:-}"
FROZEN=0
BUILD_PROFILE="--release"

usage() {
    sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
    echo "error: $*" >&2
    exit 1
}

require_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required tool not found in PATH: $1"
}

validate_plist_value() {
    local name="$1"
    local value="$2"
    [[ -n "$value" ]] || die "$name must not be empty"
    case "$value" in
        *[\<\>\&\"\']*)
            die "$name contains XML-unsafe characters: $value"
            ;;
    esac
}

unregister_app() {
    local target="$1"
    if [[ -x "$LSR" && -e "$target" ]]; then
        "$LSR" -u "$target" >/dev/null 2>&1 || true
    fi
}

human_size() {
    LC_ALL=C du -sh "$1" | awk '{print $1}'
}

exact_bytes() {
    if [[ -d "$1" ]]; then
        # Sum actual file bytes inside the bundle for reproducible size reporting.
        find "$1" -type f -exec stat -f '%z' {} + | awk '{s+=$1} END {print s+0}'
    else
        stat -f '%z' "$1"
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --out-dir)
            [[ $# -ge 2 ]] || die "--out-dir requires a directory path"
            OUT_DIR="$2"
            shift 2
            ;;
        --version)
            [[ $# -ge 2 ]] || die "--version requires a value"
            VERSION="$2"
            shift 2
            ;;
        --build)
            [[ $# -ge 2 ]] || die "--build requires a value"
            BUILD="$2"
            shift 2
            ;;
        --dmg)
            MAKE_DMG=1
            shift
            ;;
        --dmg-only)
            MAKE_DMG=1
            DMG_ONLY=1
            shift
            ;;
        --sign-identity)
            [[ $# -ge 2 ]] || die "--sign-identity requires an identity (e.g. '-' or 'Developer ID Application: ...')"
            SIGN_IDENTITY="$2"
            shift 2
            ;;
        --db)
            [[ $# -ge 2 ]] || die "--db requires a directory path"
            BLOOD_DB="$2"
            shift 2
            ;;
        --frozen)
            FROZEN=1
            shift
            ;;
        --dev)
            BUILD_PROFILE="--dev"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1 (use --help for usage)"
            ;;
    esac
done

[[ "$(uname -s)" == "Darwin" ]] || die "bundle-macos.sh must run on macOS (found $(uname -s))"

require_cmd blood
require_cmd codesign
require_cmd plutil
require_cmd ditto
require_cmd otool
if [[ "$MAKE_DMG" -eq 1 ]]; then
    require_cmd hdiutil
    require_cmd shasum
fi

[[ -f "$PLIST_TEMPLATE" ]] || die "missing Info.plist template: $PLIST_TEMPLATE"
[[ -f "$ENTITLEMENTS" ]] || die "missing entitlements plist: $ENTITLEMENTS"
[[ -f "$ICON_SRC" ]] || die "missing macOS icon source: $ICON_SRC"

if [[ -z "$BUILD" ]]; then
    BUILD="$(git -C "$REPO_ROOT" rev-parse --short HEAD 2>/dev/null || echo "$VERSION")"
fi

validate_plist_value "--version" "$VERSION"
validate_plist_value "--build" "$BUILD"

if [[ -z "$OUT_DIR" ]]; then
    OUT_DIR="$BLOOD_DIR/dist"
fi
mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"

if [[ -n "$BLOOD_DB" ]]; then
    mkdir -p "$BLOOD_DB"
    BLOOD_DB="$(cd "$BLOOD_DB" && pwd)"
fi

DMG_STAGE=""
cleanup() {
    if [[ -n "$DMG_STAGE" && -d "$DMG_STAGE" ]]; then
        unregister_app "$DMG_STAGE/Deslop.app"
        rm -rf "$DMG_STAGE"
    fi
}
trap cleanup EXIT

APP_PATH="$OUT_DIR/Deslop.app"
BIN_PATH="$APP_PATH/Contents/MacOS/Deslop"
PLIST_PATH="$APP_PATH/Contents/Info.plist"
ICON_DST="$APP_PATH/Contents/Resources/icon.icns"

# Replace any previous bundle cleanly so LaunchServices does not retain stale registrations.
if [[ -e "$APP_PATH" ]]; then
    unregister_app "$APP_PATH"
    rm -rf "$APP_PATH"
fi

mkdir -p "$APP_PATH/Contents/MacOS" "$APP_PATH/Contents/Resources"

# 1. Build native Blood executable.
BLOOD_GLOBAL_ARGS=()
if [[ -n "$BLOOD_DB" ]]; then
    BLOOD_GLOBAL_ARGS+=(--db "$BLOOD_DB")
fi
if [[ "$FROZEN" -eq 1 ]]; then
    BLOOD_GLOBAL_ARGS+=(--frozen)
fi

echo "==> Building deslop_app.main ($BUILD_PROFILE) -> $BIN_PATH"
(
    cd "$BLOOD_DIR"
    blood ${BLOOD_GLOBAL_ARGS[@]+"${BLOOD_GLOBAL_ARGS[@]}"} build deslop_app.main "$BUILD_PROFILE" -o "$BIN_PATH"
)
chmod 0755 "$BIN_PATH"

# Verify only Apple system frameworks/libraries are dynamically linked.
NON_SYSTEM_LIBS="$(
    otool -L "$BIN_PATH" | tail -n +2 | awk '{print $1}' | grep -Ev '^(/System/Library/|/usr/lib/|@executable_path/|@rpath/)' || true
)"
if [[ -n "$NON_SYSTEM_LIBS" ]]; then
    echo "warning: non-system dynamic libraries linked into Deslop binary:" >&2
    echo "$NON_SYSTEM_LIBS" >&2
fi

# 2. Populate bundle resources and render Info.plist.
cp -f "$ICON_SRC" "$ICON_DST"
chmod 0644 "$ICON_DST"

printf 'APPL????' > "$APP_PATH/Contents/PkgInfo"

PLIST_CONTENT="$(<"$PLIST_TEMPLATE")"
PLIST_CONTENT="${PLIST_CONTENT//@VERSION@/$VERSION}"
PLIST_CONTENT="${PLIST_CONTENT//@BUILD@/$BUILD}"
printf '%s\n' "$PLIST_CONTENT" > "$PLIST_PATH"
chmod 0644 "$PLIST_PATH"

plutil -lint "$PLIST_PATH"

# 3. Strip Finder/APFS extended attributes before signing and sign the bundle.
if command -v xattr >/dev/null 2>&1; then
    xattr -cr "$APP_PATH" 2>/dev/null || true
fi

if [[ "$SIGN_IDENTITY" == "-" ]]; then
    echo "==> Signing Deslop.app (ad-hoc '-')"
    codesign --force --deep --entitlements "$ENTITLEMENTS" --sign - "$APP_PATH"
else
    echo "==> Signing Deslop.app with identity '$SIGN_IDENTITY' (Hardened Runtime + timestamp)"
    codesign --force --deep --options runtime --timestamp --entitlements "$ENTITLEMENTS" --sign "$SIGN_IDENTITY" "$APP_PATH"
fi

codesign --verify --deep --strict "$APP_PATH"

APP_HUMAN="$(human_size "$APP_PATH")"
APP_BYTES="$(exact_bytes "$APP_PATH")"
BIN_BYTES="$(exact_bytes "$BIN_PATH")"
echo "    Bundle verified: $APP_PATH ($APP_HUMAN; ${APP_BYTES} bytes total, ${BIN_BYTES} bytes Mach-O binary)"

# 4. Optionally create compressed DMG + SHA-256 checksums.txt.
if [[ "$MAKE_DMG" -eq 1 ]]; then
    HOST_ARCH="$(uname -m)"
    case "$HOST_ARCH" in
        arm64) DMG_ARCH="aarch64" ;;
        x86_64) DMG_ARCH="x86_64" ;;
        *) DMG_ARCH="$HOST_ARCH" ;;
    esac

    DMG_NAME="Deslop_${VERSION}_${DMG_ARCH}.dmg"
    DMG_PATH="$OUT_DIR/$DMG_NAME"
    CHECKSUMS_PATH="$OUT_DIR/checksums.txt"

    rm -f "$DMG_PATH" "$CHECKSUMS_PATH"

    TMP_BASE="${TMPDIR:-/tmp}"
    TMP_BASE="${TMP_BASE%/}"
    DMG_STAGE="$(mktemp -d "${TMP_BASE}/deslop-dmg-stage.XXXXXX")"
    ditto "$APP_PATH" "$DMG_STAGE/Deslop.app"
    ln -s /Applications "$DMG_STAGE/Applications"

    echo "==> Creating DMG: $DMG_PATH"
    DMG_CREATED=0
    for attempt in 1 2; do
        if hdiutil create \
            -volname "Deslop ${VERSION}" \
            -srcfolder "$DMG_STAGE" \
            -ov \
            -format UDZO \
            -imagekey zlib-level=9 \
            "$DMG_PATH"; then
            DMG_CREATED=1
            break
        fi
        if [[ "$attempt" -eq 1 ]]; then
            echo "warning: hdiutil create failed on attempt 1; retrying after 2s..." >&2
            sleep 2
        fi
    done
    [[ "$DMG_CREATED" -eq 1 ]] || die "hdiutil create failed after 2 attempts"

    # Immediately unregister & remove DMG staging tree.
    unregister_app "$DMG_STAGE/Deslop.app"
    rm -rf "$DMG_STAGE"
    DMG_STAGE=""

    if [[ "$SIGN_IDENTITY" != "-" ]]; then
        echo "==> Signing DMG with identity '$SIGN_IDENTITY'"
        codesign --force --timestamp --sign "$SIGN_IDENTITY" "$DMG_PATH"
    fi

    (
        cd "$OUT_DIR"
        shasum -a 256 "$DMG_NAME" > checksums.txt
        shasum -a 256 -c checksums.txt
    )

    DMG_HUMAN="$(human_size "$DMG_PATH")"
    DMG_BYTES="$(exact_bytes "$DMG_PATH")"
    echo "    DMG verified:    $DMG_PATH ($DMG_HUMAN; ${DMG_BYTES} bytes)"
    echo "    Checksums:       $CHECKSUMS_PATH"

    if [[ "$DMG_ONLY" -eq 1 ]]; then
        unregister_app "$APP_PATH"
        rm -rf "$APP_PATH"
        echo "    Removed staging bundle (--dmg-only): $APP_PATH"
    fi
fi

if [[ -e "$APP_PATH" && "$APP_PATH" != "/Applications/Deslop.app" ]]; then
    echo ""
    echo "Note (AGENTS.md single-copy macOS rule): when finished inspecting the staged bundle, clean it up so Spotlight/LaunchServices do not show duplicate Deslop.app entries:"
    echo "  \"$LSR\" -u \"$APP_PATH\" 2>/dev/null || true"
    echo "  rm -rf \"$APP_PATH\""
fi
