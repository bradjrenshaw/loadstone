#!/bin/bash
# build_macos_app.sh — build a distributable Loadstone .app for macOS.
#
# `cmake --build build` makes a development app linked against Homebrew's
# wxWidgets, which only runs on machines that have it. This script makes the
# one you hand to users:
#   - universal (arm64 + x86_64), macOS 11+
#   - wxWidgets linked statically (built once from source, then cached)
#   - optionally a branded installer: a distribution profile baked in, its own
#     name and bundle id
#   - signed: ad-hoc by default (Apple Silicon refuses to run unsigned code;
#     Gatekeeper still asks on first open), or with a Developer ID and
#     notarized by Apple, which opens without a prompt (see Signing below)
#   - with --dmg, also a disk image holding the app and an Applications
#     shortcut: what users download, and what self-update installs from
#
# Usage:
#   scripts/build_macos_app.sh                                   the manager
#   scripts/build_macos_app.sh --profile <profile.json> \
#       --name "Blindfold Installer" --bundle-id com.example.installer \
#       --out <dir> [--dmg <file.dmg>]
#
# The app lands at <out>/<name>.app (default: dist/Loadstone.app).
#
# Signing, from the environment (all optional):
#   LOADSTONE_SIGN_IDENTITY   a "Developer ID Application: ..." identity in a
#                             keychain on the search list; signs the app (with
#                             the hardened runtime) and the disk image
#   LOADSTONE_NOTARY_KEY      App Store Connect API key file (AuthKey_*.p8)
#   LOADSTONE_NOTARY_KEY_ID   its Key ID
#   LOADSTONE_NOTARY_ISSUER   the team's Issuer ID
# With an identity and all three notary values, the disk image (or, without
# --dmg, the app) is sent to Apple for notarization and the ticket stapled to
# it. That takes a few minutes; the wait gives up after
# LOADSTONE_NOTARY_TIMEOUT (default 45m; Apple can sit on a new account's
# first submissions for hours).
# Needs: Xcode command line tools, cmake, rustup targets aarch64-apple-darwin
# and x86_64-apple-darwin. The wxWidgets build goes to
# ~/Library/Caches/loadstone/ (override with LOADSTONE_WX_PREFIX).

set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
profile=""
name="Loadstone"
bundle_id="com.bradjrenshaw.loadstone"
out="$repo/dist"
dmg=""
while [ $# -gt 0 ]; do
    case "$1" in
        --profile) profile="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"; shift 2 ;;
        --name) name="$2"; shift 2 ;;
        --bundle-id) bundle_id="$2"; shift 2 ;;
        --out) mkdir -p "$2"; out="$(cd "$2" && pwd)"; shift 2 ;;
        --dmg) mkdir -p "$(dirname "$2")"; dmg="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"; shift 2 ;;
        -h|--help) sed -n '2,38p' "$0"; exit 0 ;;
        *) echo "Unknown argument: $1" >&2; exit 2 ;;
    esac
done
[ -z "$profile" ] || [ -f "$profile" ] || { echo "Profile not found: $profile" >&2; exit 1; }
mkdir -p "$out"

step() { echo "== $*"; }

identity="${LOADSTONE_SIGN_IDENTITY:-}"
notary_key="${LOADSTONE_NOTARY_KEY:-}"
notary_key_id="${LOADSTONE_NOTARY_KEY_ID:-}"
notary_issuer="${LOADSTONE_NOTARY_ISSUER:-}"
notarize=0
if [ -n "$notary_key$notary_key_id$notary_issuer" ]; then
    [ -n "$identity" ] || { echo "Notarization needs LOADSTONE_SIGN_IDENTITY: Apple only notarizes Developer ID signed code." >&2; exit 1; }
    [ -f "$notary_key" ] || { echo "LOADSTONE_NOTARY_KEY is not a file: $notary_key" >&2; exit 1; }
    [ -n "$notary_key_id" ] && [ -n "$notary_issuer" ] || { echo "Notarization needs LOADSTONE_NOTARY_KEY_ID and LOADSTONE_NOTARY_ISSUER too." >&2; exit 1; }
    notarize=1
fi

# Send a .dmg or .zip to Apple and wait for the verdict; on a refusal, print
# Apple's log, which names the file and the reason.
notarize_file() {
    local out id
    out="$(xcrun notarytool submit "$1" --key "$notary_key" --key-id "$notary_key_id" \
        --issuer "$notary_issuer" --wait --timeout "${LOADSTONE_NOTARY_TIMEOUT:-45m}" 2>&1)" \
        || { echo "$out" >&2; exit 1; }
    id="$(echo "$out" | awk '/^ *id:/ { print $2; exit }')"
    if ! echo "$out" | grep -q "status: Accepted"; then
        echo "$out" >&2
        if echo "$out" | grep -q "status: In Progress"; then
            echo "Apple is still processing submission $id. Nothing is wrong with the build: check later with 'xcrun notarytool info $id', then staple the ticket with 'xcrun stapler staple'." >&2
            exit 1
        fi
        [ -z "$id" ] || xcrun notarytool log "$id" --key "$notary_key" --key-id "$notary_key_id" \
            --issuer "$notary_issuer" >&2 || true
        echo "Apple did not notarize $(basename "$1")." >&2
        exit 1
    fi
    echo "   notarized (submission $id)"
}
export MACOSX_DEPLOYMENT_TARGET=11.0
jobs="$(sysctl -n hw.ncpu)"

# --- wxWidgets, static and universal ----------------------------------------
# 3.2.x to match the Windows build. Built with its bundled image/zlib/expat/
# regex copies so nothing from Homebrew leaks into the link.
wx_version=3.2.8
wx_prefix="${LOADSTONE_WX_PREFIX:-$HOME/Library/Caches/loadstone/wx-$wx_version-static-universal}"
if [ ! -x "$wx_prefix/bin/wx-config" ]; then
    step "Building wxWidgets $wx_version (static, universal; one-time, several minutes)"
    work="$(mktemp -d "${TMPDIR:-/tmp}/loadstone-wx-XXXXXX")"
    curl -fsSL -o "$work/wx.tar.bz2" \
        "https://github.com/wxWidgets/wxWidgets/releases/download/v$wx_version/wxWidgets-$wx_version.tar.bz2"
    tar -xjf "$work/wx.tar.bz2" -C "$work"
    mkdir "$work/build"
    (cd "$work/build" && "../wxWidgets-$wx_version/configure" \
        --prefix="$wx_prefix" \
        --disable-shared \
        --enable-universal_binary=arm64,x86_64 \
        --with-osx_cocoa \
        --with-macosx-version-min=11.0 \
        --with-libpng=builtin --with-libjpeg=builtin --with-libtiff=builtin \
        --with-zlib=builtin --with-expat=builtin --with-regex=builtin \
        --without-liblzma --without-libcurl \
        --disable-webview --disable-mediactrl \
        >"$work/configure.log" 2>&1 || { tail -30 "$work/configure.log" >&2; exit 1; })
    (cd "$work/build" && make -j"$jobs" >"$work/make.log" 2>&1 || { tail -30 "$work/make.log" >&2; exit 1; })
    (cd "$work/build" && make install >/dev/null)
    rm -rf "$work"
fi
echo "   wxWidgets: $wx_prefix"

# --- The Rust bridge, both architectures ------------------------------------
universal_dir="$repo/target/universal-apple-darwin/release"
mkdir -p "$universal_dir"
for t in aarch64-apple-darwin x86_64-apple-darwin; do
    step "Building loadstone-bridge ($t)"
    (cd "$repo" && cargo build -q -p loadstone-bridge --release --target "$t")
done
lipo -create \
    "$repo/target/aarch64-apple-darwin/release/libloadstone_bridge.a" \
    "$repo/target/x86_64-apple-darwin/release/libloadstone_bridge.a" \
    -output "$universal_dir/libloadstone_bridge.a"

# --- The app ----------------------------------------------------------------
step "Building $name.app"
build="$repo/build-dist"
rm -rf "$build"
cmake -S "$repo/app" -B "$build" -G "Unix Makefiles" \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_OSX_ARCHITECTURES="arm64;x86_64" \
    -DCMAKE_OSX_DEPLOYMENT_TARGET=11.0 \
    -DwxWidgets_CONFIG_EXECUTABLE="$wx_prefix/bin/wx-config" \
    -DLOADSTONE_BRIDGE_LIB="$universal_dir/libloadstone_bridge.a" \
    -DLOADSTONE_CXXBRIDGE_DIR="$repo/target/aarch64-apple-darwin/cxxbridge" \
    -DLOADSTONE_EMBED_PROFILE="$profile" \
    -DLOADSTONE_APP_NAME="$name" \
    -DLOADSTONE_BUNDLE_ID="$bundle_id" \
    >/dev/null
cmake --build "$build" -j"$jobs" >/dev/null

app="$out/$name.app"
rm -rf "$app"
cp -R "$build/$name.app" "$app"
if [ -n "$identity" ]; then
    # The hardened runtime and a secure timestamp are what notarization asks for.
    codesign --force --options runtime --timestamp --sign "$identity" "$app"
    codesign --verify --strict "$app"
else
    codesign --force --deep --sign - "$app"
fi

# --- Check it is self-contained ---------------------------------------------
exe="$app/Contents/MacOS/$name"
if otool -L "$exe" | grep -q -e /opt/homebrew -e /usr/local; then
    echo "ERROR: $exe still links something outside the system:" >&2
    otool -L "$exe" >&2
    exit 1
fi
lipo -info "$exe"
echo "Built $app"

if [ "$notarize" = "1" ] && [ -z "$dmg" ]; then
    step "Notarizing $name.app"
    zip="$(mktemp -d "${TMPDIR:-/tmp}/loadstone-notary-XXXXXX")/$name.zip"
    ditto -c -k --keepParent "$app" "$zip"
    notarize_file "$zip"
    rm -rf "$(dirname "$zip")"
    xcrun stapler staple -q "$app"
fi

# --- Disk image ---------------------------------------------------------------
# The app beside an Applications shortcut: open the image, copy the app over.
# No Finder window styling: that needs a logged-in Finder (not CI), and
# screen-reader users get nothing from icon positions anyway.
if [ -n "$dmg" ]; then
    step "Building $(basename "$dmg")"
    image_root="$(mktemp -d "${TMPDIR:-/tmp}/loadstone-dmg-XXXXXX")"
    ditto "$app" "$image_root/$name.app"
    ln -s /Applications "$image_root/Applications"
    rm -f "$dmg"
    hdiutil create -quiet -volname "$name" -srcfolder "$image_root" -fs HFS+ \
        -format UDZO -ov "$dmg"
    rm -rf "$image_root"
    if [ -n "$identity" ]; then
        codesign --force --timestamp --sign "$identity" "$dmg"
    fi
    if [ "$notarize" = "1" ]; then
        # One submission covers the image and the app inside it; the ticket is
        # stapled to the image, the thing users download.
        step "Notarizing $(basename "$dmg")"
        notarize_file "$dmg"
        xcrun stapler staple -q "$dmg"
    fi
    echo "Built $dmg"
fi
