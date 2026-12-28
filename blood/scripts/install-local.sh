#!/usr/bin/env bash
# Single-copy local macOS installer for the native Blood build of Deslop.
#
# Strictly enforces all 7 rules from AGENTS.md:
#   1. Stops any running Deslop process (`pkill -ix deslop || true`).
#   2. Builds and verifies a staged `Deslop.app` (`plutil -lint` + `codesign --verify --deep --strict`)
#      BEFORE touching `/Applications/Deslop.app`.
#   3. Removes `~/Applications/Deslop.app` (`lsregister -u` + `rm -rf`) and old `/Applications/Deslop.app`,
#      then installs the fresh bundle into `/Applications/Deslop.app` via `ditto`.
#   4. Unregisters (`lsregister -u`) and removes the staging copy so Spotlight, LaunchServices,
#      and Full Disk Access never list duplicate `Deslop.app` entries.
#   5. Re-registers `/Applications/Deslop.app` (`lsregister -f`) and verifies
#      `codesign --verify --deep --strict /Applications/Deslop.app`.
#   6. NEVER touches `~/Library/Application Support/Deslop`.
#   7. Supports `--dry-run` (and optional `--dry-run --build-stage`) for safe verification without
#      modifying `/Applications/Deslop.app`.
#
# Usage:
#   blood/scripts/install-local.sh [OPTIONS]
#
# Options:
#   --dry-run                 Print the full install plan and verify prerequisites without modifying
#                             `/Applications/Deslop.app`, `~/Applications/Deslop.app`, or running processes.
#   --build-stage             With `--dry-run`, also run `bundle-macos.sh` in a temporary staging dir,
#                             verify `plutil` + `codesign`, and clean up staging without installing.
#   --version <VER>           Bundle version (default: 0.2.0)
#   --build <BUILD>           Bundle build ID (default: $DESLOP_BUILD or `<short-sha>-local`)
#   --sign-identity <ID>      codesign identity (default: "${SIGN_IDENTITY:--}" ad-hoc)
#   --db <DIR>                Custom Blood store DB directory passed to `bundle-macos.sh`
#   --frozen                  Pass `--frozen` to `bundle-macos.sh`
#   --dev                     Build debug/dev binary instead of release
#   -h, --help                Show this help and exit

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BLOOD_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd "$BLOOD_DIR/.." && pwd)"
BUNDLE_SCRIPT="$SCRIPT_DIR/bundle-macos.sh"

LSR="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
DST="/Applications/Deslop.app"
USER_APP="$HOME/Applications/Deslop.app"
APP_SUPPORT_DIR="$HOME/Library/Application Support/Deslop"

DRY_RUN=0
BUILD_STAGE=0
VERSION="0.2.0"
BUILD="${DESLOP_BUILD:-}"
SIGN_IDENTITY="${SIGN_IDENTITY:--}"
BLOOD_DB="${BLOOD_DB:-}"
FROZEN=0
DEV_BUILD=0

usage() {
    sed -n '2,32p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
    echo "error: $*" >&2
    exit 1
}

require_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required tool not found in PATH: $1"
}

unregister_app() {
    local target="$1"
    if [[ -x "$LSR" && -e "$target" ]]; then
        "$LSR" -u "$target" >/dev/null 2>&1 || true
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --build-stage)
            BUILD_STAGE=1
            shift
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
        --sign-identity)
            [[ $# -ge 2 ]] || die "--sign-identity requires an identity"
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
            DEV_BUILD=1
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

[[ "$(uname -s)" == "Darwin" ]] || die "install-local.sh must run on macOS (found $(uname -s))"

require_cmd blood
require_cmd codesign
require_cmd ditto
require_cmd plutil
require_cmd pkill

[[ -x "$BUNDLE_SCRIPT" || -f "$BUNDLE_SCRIPT" ]] || die "missing bundle script: $BUNDLE_SCRIPT"
[[ -x "$LSR" ]] || die "missing LaunchServices lsregister tool: $LSR"
[[ -f "$BLOOD_DIR/bundle/macos/Info.plist.in" ]] || die "missing Info.plist.in"
[[ -f "$BLOOD_DIR/bundle/macos/entitlements.plist" ]] || die "missing entitlements.plist"
[[ -f "$REPO_ROOT/app/src-tauri/icons/icon.icns" ]] || die "missing icon.icns"

if [[ -z "$BUILD" ]]; then
    SHA="$(git -C "$REPO_ROOT" rev-parse --short HEAD 2>/dev/null || echo "dev")"
    BUILD="${SHA}-local"
fi

if [[ -n "$BLOOD_DB" ]]; then
    mkdir -p "$BLOOD_DB"
    BLOOD_DB="$(cd "$BLOOD_DB" && pwd)"
fi

BUNDLE_ARGS=(
    --version "$VERSION"
    --build "$BUILD"
    --sign-identity "$SIGN_IDENTITY"
)
if [[ -n "$BLOOD_DB" ]]; then
    BUNDLE_ARGS+=(--db "$BLOOD_DB")
fi
if [[ "$FROZEN" -eq 1 ]]; then
    BUNDLE_ARGS+=(--frozen)
fi
if [[ "$DEV_BUILD" -eq 1 ]]; then
    BUNDLE_ARGS+=(--dev)
fi

TMP_BASE="${TMPDIR:-/tmp}"
TMP_BASE="${TMP_BASE%/}"

STAGE_DIR=""
cleanup() {
    if [[ -n "$STAGE_DIR" && -d "$STAGE_DIR" ]]; then
        unregister_app "$STAGE_DIR/Deslop.app"
        rm -rf "$STAGE_DIR"
    fi
}
trap cleanup EXIT

if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "==> [DRY-RUN] Deslop Blood local macOS install plan"
    echo "    Version:         $VERSION (build: $BUILD)"
    echo "    Sign identity:   $SIGN_IDENTITY"
    echo "    Destination:     $DST"
    echo "    User data kept:  $APP_SUPPORT_DIR (NEVER touched)"
    if [[ -n "$BLOOD_DB" ]]; then
        echo "    Blood store DB:  $BLOOD_DB"
    fi
    echo ""

    if [[ "$BUILD_STAGE" -eq 1 ]]; then
        STAGE_DIR="$(mktemp -d "${TMP_BASE}/deslop-install-dryrun.XXXXXX")"
        STAGE_APP="$STAGE_DIR/Deslop.app"
        echo "[dry-run] Building and verifying staged bundle in $STAGE_DIR..."
        bash "$BUNDLE_SCRIPT" --out-dir "$STAGE_DIR" "${BUNDLE_ARGS[@]}"
        plutil -lint "$STAGE_APP/Contents/Info.plist"
        codesign --verify --deep --strict "$STAGE_APP"
        echo "[dry-run] Pre-replace bundle verification passed; cleaning up staging bundle..."
        unregister_app "$STAGE_APP"
        rm -rf "$STAGE_DIR"
        STAGE_DIR=""
        echo ""
    else
        echo "[dry-run] Would run:"
        echo "  1. pkill -ix deslop || true"
        echo "  2. STAGE_DIR=\$(mktemp -d \"\${TMPDIR:-/tmp}/deslop-install.XXXXXX\")"
        printf '     bash %q --out-dir "$STAGE_DIR"' "$BUNDLE_SCRIPT"
        for arg in "${BUNDLE_ARGS[@]}"; do
            printf ' %q' "$arg"
        done
        printf '\n'
        echo "     plutil -lint \"\$STAGE_DIR/Deslop.app/Contents/Info.plist\""
        echo "     codesign --verify --deep --strict \"\$STAGE_DIR/Deslop.app\""
    fi

    echo "[dry-run] Would then replace installed bundle atomically:"
    echo "  3. \"$LSR\" -u \"$USER_APP\" 2>/dev/null || true"
    echo "     rm -rf \"$USER_APP\""
    echo "     rm -rf \"$DST\""
    echo "     ditto \"\$STAGE_DIR/Deslop.app\" \"$DST\""
    echo "  4. \"$LSR\" -u \"\$STAGE_DIR/Deslop.app\" 2>/dev/null || true"
    echo "     rm -rf \"\$STAGE_DIR\""
    echo "  5. \"$LSR\" -f \"$DST\""
    echo "     codesign --verify --deep --strict \"$DST\""
    echo "  6. User data untouched: \"$APP_SUPPORT_DIR\""
    echo ""
    echo "[dry-run] No changes were made to $DST, $USER_APP, running processes, or user data."
    exit 0
fi

# 1. Stop any running Deslop instance (AGENTS.md rule 1).
echo "==> [1/5] Stopping any running Deslop process"
pkill -ix deslop || true

# 2. Build and verify staged bundle BEFORE replacing /Applications/Deslop.app (AGENTS.md rule 4).
STAGE_DIR="$(mktemp -d "${TMP_BASE}/deslop-install.XXXXXX")"
STAGE_APP="$STAGE_DIR/Deslop.app"

echo "==> [2/5] Building and verifying staged Deslop.app in $STAGE_DIR"
bash "$BUNDLE_SCRIPT" --out-dir "$STAGE_DIR" "${BUNDLE_ARGS[@]}"
plutil -lint "$STAGE_APP/Contents/Info.plist"
codesign --verify --deep --strict "$STAGE_APP"

# 3. Remove duplicate user copy and old /Applications copy, then install fresh copy (AGENTS.md rule 5).
echo "==> [3/5] Installing fresh single copy to $DST"
unregister_app "$USER_APP"
rm -rf "$USER_APP"
rm -rf "$DST"
ditto "$STAGE_APP" "$DST"

# 4. Unregister and delete staging copy so Spotlight/LaunchServices/FDA never show two entries.
echo "==> [4/5] Unregistering and removing staging copy"
unregister_app "$STAGE_APP"
rm -rf "$STAGE_DIR"
STAGE_DIR=""

# 5. Re-register /Applications/Deslop.app and verify signature in place.
echo "==> [5/5] Registering and verifying $DST"
"$LSR" -f "$DST"
codesign --verify --deep --strict "$DST"

echo ""
echo "Installed single copy: $DST (version $VERSION, build $BUILD)"
echo "User data preserved:   $APP_SUPPORT_DIR (untouched)"
if [[ "$SIGN_IDENTITY" == "-" ]]; then
    echo "Note: ad-hoc signing changes the CDHash on reinstall; macOS may ask to confirm launch once and re-grant Full Disk Access."
fi
